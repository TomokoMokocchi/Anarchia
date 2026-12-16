//! What differs between desktop and the phones (Android / iOS). File dialogs: `rfd` on desktop; on
//! the phones they return nothing for now (each platform's own file picker comes later).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use rfd::FileDialog;

#[cfg(any(target_os = "android", target_os = "ios"))]
#[derive(Default)]
pub struct FileDialog;
#[cfg(any(target_os = "android", target_os = "ios"))]
impl FileDialog {
    pub fn new() -> Self { FileDialog }
    pub fn set_title(self, _t: impl Into<String>) -> Self { self }
    pub fn set_file_name(self, _n: impl Into<String>) -> Self { self }
    pub fn add_filter(self, _name: impl Into<String>, _ext: &[impl ToString]) -> Self { self }
    pub fn pick_file(self) -> Option<std::path::PathBuf> { None }
    pub fn pick_files(self) -> Option<Vec<std::path::PathBuf>> { None }
    pub fn pick_folder(self) -> Option<std::path::PathBuf> { None }
    pub fn save_file(self) -> Option<std::path::PathBuf> { None }
}

/// Show or hide the on-screen keyboard (Android; a no-op on desktop). Called when a text box gains
/// or loses focus.
#[cfg(not(target_os = "android"))]
pub fn soft_keyboard(_show: bool) {}
#[cfg(target_os = "android")]
pub fn soft_keyboard(show: bool) {
    // NativeActivity doesn't open the keyboard by itself: ask Android's input method service.
    if let Err(e) = jni_soft_keyboard(show) {
        tracing::warn!("keyboard via JNI failed ({e}); trying the activity's own call");
        if let Some(app) = ANDROID_APP.lock().unwrap().clone() { if show { app.show_soft_input(true); } else { app.hide_soft_input(true); } }
    }
}
#[cfg(target_os = "android")]
/// The current activity (replaced when the app is opened again while its engine kept running).
pub static ANDROID_APP: std::sync::Mutex<Option<winit::platform::android::activity::AndroidApp>> = std::sync::Mutex::new(None);
#[cfg(target_os = "android")]
fn jni_soft_keyboard(show: bool) -> Result<(), jni::errors::Error> {
    use jni::objects::{JObject, JValue};
    let ctx = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }?;
    let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
    let mut env = vm.attach_current_thread()?;
    let name = env.new_string("input_method")?; // Context.INPUT_METHOD_SERVICE
    let imm = env.call_method(&activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?.l()?;
    let window = env.call_method(&activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
    let view = env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
    if show {
        env.call_method(&imm, "showSoftInput", "(Landroid/view/View;I)Z", &[JValue::Object(&view), JValue::Int(0)])?;
    } else {
        let token = env.call_method(&view, "getWindowToken", "()Landroid/os/IBinder;", &[])?.l()?;
        env.call_method(&imm, "hideSoftInputFromWindow", "(Landroid/os/IBinder;I)Z", &[JValue::Object(&token), JValue::Int(0)])?;
    }
    Ok(())
}

/// Space taken by the status bar (top), navigation bar (bottom) and on-screen keyboard, in pixels.
/// Android only (zeros elsewhere, or on Android before 11).
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Insets { pub top: f32, pub bottom: f32, pub ime: f32 }
#[cfg(not(target_os = "android"))]
pub fn insets() -> Insets { Insets::default() }
#[cfg(target_os = "android")]
pub fn insets() -> Insets { jni_insets().unwrap_or_default() }
#[cfg(target_os = "android")]
fn jni_insets() -> Result<Insets, jni::errors::Error> {
    use jni::objects::{JObject, JValue};
    let ctx = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }?;
    let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
    let mut env = vm.attach_current_thread()?;
    let window = env.call_method(&activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
    let view = env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
    let wi = env.call_method(&view, "getRootWindowInsets", "()Landroid/view/WindowInsets;", &[])?.l()?;
    if wi.is_null() { return Ok(Insets::default()); }
    // WindowInsets.Type: STATUS_BARS = 1, NAVIGATION_BARS = 2, CAPTION_BAR = 4, IME = 8 (Android 11+).
    let mut get = |types: i32| -> Result<(i32, i32), jni::errors::Error> {
        let ins = env.call_method(&wi, "getInsets", "(I)Landroid/graphics/Insets;", &[JValue::Int(types)])?.l()?;
        Ok((env.get_field(&ins, "top", "I")?.i()?, env.get_field(&ins, "bottom", "I")?.i()?))
    };
    let (top, bottom) = get(1 | 2 | 4)?;
    let (_, ime) = get(8)?;
    Ok(Insets { top: top as f32, bottom: bottom as f32, ime: ime as f32 })
}

/// Android: our Java class (loaded through the app's class loader; FindClass can't see it from
/// native threads).
#[cfg(target_os = "android")]
fn check_job_class<'a>(env: &mut jni::JNIEnv<'a>, activity: &jni::objects::JObject) -> Result<jni::objects::JClass<'a>, jni::errors::Error> { app_class(env, activity, "org.anarchia.app.CheckJob") }
#[cfg(target_os = "android")]
fn app_class<'a>(env: &mut jni::JNIEnv<'a>, activity: &jni::objects::JObject, class: &str) -> Result<jni::objects::JClass<'a>, jni::errors::Error> {
    use jni::objects::JValue;
    let loader = env.call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
    let name = env.new_string(class)?;
    Ok(env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?.l()?.into())
}
/// Android: the Java VM and the application context, kept for calls made while no activity is
/// around (the engine keeps running after the screen closes: notifications, the service).
#[cfg(target_os = "android")]
static JVM: std::sync::OnceLock<jni::JavaVM> = std::sync::OnceLock::new();
#[cfg(target_os = "android")]
static APP_CTX: std::sync::OnceLock<jni::objects::GlobalRef> = std::sync::OnceLock::new();
/// Call our Java bridge (CheckJob) with the application context.
#[cfg(target_os = "android")]
fn with_bridge<R>(f: impl FnOnce(&mut jni::JNIEnv, &jni::objects::JObject, jni::objects::JClass) -> Result<R, jni::errors::Error>) -> Result<R, jni::errors::Error> { with_class("org.anarchia.app.CheckJob", f) }
/// Call one of our Java classes with the application context.
#[cfg(target_os = "android")]
fn with_class<R>(name: &str, f: impl FnOnce(&mut jni::JNIEnv, &jni::objects::JObject, jni::objects::JClass) -> Result<R, jni::errors::Error>) -> Result<R, jni::errors::Error> {
    let vm = JVM.get().ok_or(jni::errors::Error::NullPtr("no Java VM yet"))?;
    let ctx = APP_CTX.get().ok_or(jni::errors::Error::NullPtr("no app context yet"))?;
    let mut env = vm.attach_current_thread()?;
    let class = app_class(&mut env, ctx.as_obj(), name)?;
    f(&mut env, ctx.as_obj(), class)
}
/// Android Keystore (SavedPass.java): encrypt / decrypt with a key that never leaves it.
#[cfg(target_os = "android")]
pub fn keystore(seal: bool, data: &[u8]) -> Option<Vec<u8>> {
    let r = with_class("org.anarchia.app.SavedPass", |env, ctx, class| {
        use jni::objects::JValue;
        let arr = env.byte_array_from_slice(data)?;
        let out = env.call_static_method(class, if seal { "seal" } else { "open" }, "(Landroid/content/Context;[B)[B", &[JValue::Object(ctx), JValue::Object(&arr)])?.l()?;
        if out.is_null() { return Ok(None); }
        Ok(Some(env.convert_byte_array(jni::objects::JByteArray::from(out))?))
    });
    match r { Ok(v) => v, Err(e) => { tracing::warn!("keystore: {e}"); None } }
}
#[cfg(target_os = "android")]
pub fn keystore_forget() {
    let _ = with_class("org.anarchia.app.SavedPass", |env, ctx, class| { env.call_static_method(class, "forget", "(Landroid/content/Context;)V", &[jni::objects::JValue::Object(ctx)])?; Ok(()) });
}
/// Android, at start: notification channel + permission, and the 15-minute background check.
#[cfg(target_os = "android")]
pub fn android_setup() {
    let r = (|| -> Result<(), jni::errors::Error> {
        use jni::objects::{JObject, JValue};
        let ctx = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }?;
        let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
        let mut env = vm.attach_current_thread()?;
        if APP_CTX.get().is_none() {
            let app = env.call_method(&activity, "getApplicationContext", "()Landroid/content/Context;", &[])?.l()?;
            let _ = APP_CTX.set(env.new_global_ref(app)?);
        }
        let class = check_job_class(&mut env, &activity)?;
        env.call_static_method(class, "setup", "(Landroid/app/Activity;)V", &[JValue::Object(&activity)])?;
        drop(env);
        if JVM.get().is_none() { let _ = JVM.set(unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }?); }
        Ok(())
    })();
    if let Err(e) = r { tracing::warn!("background check setup failed: {e}"); }
}

/// "Keep running in the background" (Android: a foreground service keeps the process, and so
/// the engine, alive after the screen closes). No-op elsewhere.
#[cfg(not(target_os = "android"))]
pub fn keep_running(_on: bool) {}
#[cfg(target_os = "android")]
pub fn keep_running(on: bool) {
    let r = with_bridge(|env, ctx, class| { env.call_static_method(class, "keepRunning", "(Landroid/content/Context;Z)V", &[jni::objects::JValue::Object(ctx), jni::objects::JValue::Bool(on as u8)])?; Ok(()) });
    if let Err(e) = r { tracing::warn!("keep running in the background: {e}"); }
}
/// Is the app exempt from battery optimization? (Always true off Android.)
#[cfg(not(target_os = "android"))]
pub fn battery_unrestricted() -> bool { true }
#[cfg(target_os = "android")]
pub fn battery_unrestricted() -> bool {
    with_bridge(|env, ctx, class| env.call_static_method(class, "batteryUnrestricted", "(Landroid/content/Context;)Z", &[jni::objects::JValue::Object(ctx)])?.z()).unwrap_or(false)
}
/// Ask Android to exempt the app from battery optimization (its own dialog).
#[cfg(not(target_os = "android"))]
pub fn ask_battery_unrestricted() {}
#[cfg(target_os = "android")]
pub fn ask_battery_unrestricted() {
    let r = with_bridge(|env, ctx, class| { env.call_static_method(class, "askBattery", "(Landroid/content/Context;)V", &[jni::objects::JValue::Object(ctx)])?; Ok(()) });
    if let Err(e) = r { tracing::warn!("battery exemption: {e}"); }
}
/// The app's page in Android's settings (some phones have extra battery switches there).
#[cfg(not(target_os = "android"))]
pub fn open_app_settings() {}
#[cfg(target_os = "android")]
pub fn open_app_settings() {
    let r = with_bridge(|env, ctx, class| { env.call_static_method(class, "openAppSettings", "(Landroid/content/Context;)V", &[jni::objects::JValue::Object(ctx)])?; Ok(()) });
    if let Err(e) = r { tracing::warn!("app settings: {e}"); }
}
/// A system notification (phones; desktop uses the in-app toast and taskbar flash).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn system_notify(_title: &str, _body: &str) {}
/// iOS: a silent local notification via the Objective-C glue (UNUserNotificationCenter).
#[cfg(target_os = "ios")]
pub fn system_notify(title: &str, body: &str) { ios::notify(title, body); }
#[cfg(target_os = "android")]
pub fn system_notify(title: &str, body: &str) {
    // The application context: this also runs while the screen is closed (no activity then).
    let r = with_bridge(|env, ctx, class| {
        use jni::objects::JValue;
        let (t, b) = (env.new_string(title)?, env.new_string(body)?);
        env.call_static_method(class, "post", "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V", &[JValue::Object(ctx), JValue::Object(&t), JValue::Object(&b)])?;
        Ok(())
    });
    if let Err(e) = r { tracing::warn!("notification failed: {e}"); }
}

/// What to pick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PickKind { AnyFile, Image, Camera, /// A picture or a video.
    Media }
/// Pick a file. Desktop: the dialog answers right away (`Some(Some(path))`, `Some(None)` =
/// cancelled). Android: Android's picker/camera opens and this returns None; the answer comes
/// later from `poll_pick`.
pub fn start_pick(kind: PickKind, title: &str) -> Option<Option<std::path::PathBuf>> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let d = rfd::FileDialog::new().set_title(title);
        let d = if kind == PickKind::AnyFile { d } else if kind == PickKind::Media { d.add_filter("Pictures and videos", &["png", "jpg", "jpeg", "webp", "gif", "mp4", "m4v", "mov", "webm", "mkv", "avi", "3gp"]) } else { d.add_filter("Images", &["png", "jpg", "jpeg", "webp", "bmp", "gif"]) };
        Some(d.pick_file())
    }
    // iOS: PHPickerViewController (images), UIDocumentPickerViewController (files) or the camera; the
    // chosen file is copied into the sandbox and its path returned later by `poll_pick`.
    #[cfg(target_os = "ios")]
    {
        let _ = title;
        ios::pick(match kind { PickKind::AnyFile | PickKind::Media => 0, PickKind::Image => 1, PickKind::Camera => 2 });
        None
    }
    #[cfg(target_os = "android")]
    {
        let _ = title;
        let r = with_activity(|env, activity| {
            use jni::objects::JValue;
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            if kind == PickKind::Camera { env.call_static_method(class, "camera", "(Landroid/app/NativeActivity;)V", &[JValue::Object(activity)])?; }
            else {
                let mime = env.new_string(if kind == PickKind::Image { "image/*" } else { "*/*" })?;
                env.call_static_method(class, "pick", "(Landroid/app/NativeActivity;Ljava/lang/String;)V", &[JValue::Object(activity), JValue::Object(&mime)])?;
            }
            Ok(())
        });
        if let Err(e) = r { tracing::warn!("picker: {e}"); return Some(None); }
        None
    }
}
/// Phones: the picker's answer once it's there (`Some(None)` = cancelled). Desktop: always None.
pub fn poll_pick() -> Option<Option<std::path::PathBuf>> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    { None }
    #[cfg(target_os = "ios")]
    { ios::take_picked() }
    #[cfg(target_os = "android")]
    {
        with_activity(|env, activity| {
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            let s = env.call_static_method(class, "takePicked", "()Ljava/lang/String;", &[])?.l()?;
            if s.is_null() { return Ok(None); }
            let p: String = env.get_string(&jni::objects::JString::from(s))?.into();
            Ok(Some(if p.is_empty() { None } else { Some(std::path::PathBuf::from(p)) }))
        }).unwrap_or(Some(None))
    }
}
/// Save `bytes` as a file the user keeps. Desktop: a save dialog. Android: the Downloads folder.
/// Ok(Some(where)) / Ok(None) = cancelled.
pub fn save_file_as(name: &str, bytes: &[u8], what: &str, ext: &str) -> Result<Option<String>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let Some(p) = rfd::FileDialog::new().set_file_name(name).add_filter(what, &[ext]).save_file() else { return Ok(None) };
        std::fs::write(&p, bytes).map_err(|e| e.to_string())?;
        Ok(Some(p.display().to_string()))
    }
    // iOS: write into the app's Documents folder (visible in the Files app) and return the path.
    #[cfg(target_os = "ios")]
    { let _ = (what, ext); Ok(ios::save(name, bytes)) }
    #[cfg(target_os = "android")]
    {
        let _ = (what, ext);
        with_activity(|env, activity| {
            use jni::objects::JValue;
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            let n = env.new_string(name)?;
            let b = env.byte_array_from_slice(bytes)?;
            let r = env.call_static_method(class, "saveDownload", "(Landroid/content/Context;Ljava/lang/String;[B)Ljava/lang/String;", &[JValue::Object(activity), JValue::Object(&n), JValue::Object(&b)])?.l()?;
            if r.is_null() { return Ok(Err("couldn't save to Downloads".to_string())); }
            Ok(Ok(Some(env.get_string(&jni::objects::JString::from(r))?.into())))
        }).map_err(|e| e.to_string())?
    }
}
#[cfg(target_os = "android")]
fn load_class<'a>(env: &mut jni::JNIEnv<'a>, activity: &jni::objects::JObject, name: &str) -> Result<jni::objects::JClass<'a>, jni::errors::Error> {
    use jni::objects::JValue;
    let loader = env.call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
    let n = env.new_string(name)?;
    Ok(env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&n)])?.l()?.into())
}
#[cfg(target_os = "android")]
fn with_activity<T>(f: impl FnOnce(&mut jni::JNIEnv, &jni::objects::JObject) -> Result<T, jni::errors::Error>) -> Result<T, jni::errors::Error> {
    let ctx = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }?;
    let activity = unsafe { jni::objects::JObject::from_raw(ctx.context().cast()) };
    let mut env = vm.attach_current_thread()?;
    f(&mut env, &activity)
}

/// Open a sign-in page (cloud account, Google's picker). Android: Anarchia's own browser window, so
/// the app stays in front and its local listener isn't frozen. Desktop: the real browser.
pub fn open_sign_in(ctx: &eframe::egui::Context, url: &str) {
    #[cfg(target_os = "android")]
    {
        let _ = ctx;
        let r = with_activity(|env, activity| {
            use jni::objects::JValue;
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            let u = env.new_string(url)?;
            env.call_static_method(class, "showWeb", "(Landroid/app/NativeActivity;Ljava/lang/String;)V", &[JValue::Object(activity), JValue::Object(&u)])?;
            Ok(())
        });
        if let Err(e) = r { tracing::warn!("sign-in window: {e}"); }
    }
    // iOS: Anarchia's own WKWebView window (like Android), so the redirect back to 127.0.0.1 reaches
    // the app's local listener.
    #[cfg(target_os = "ios")]
    { let _ = ctx; ios::web_open(url); }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    ctx.open_url(eframe::egui::OpenUrl::new_tab(url));
}
/// Close the in-app sign-in / web window (phones; the sign-in or player finished).
pub fn close_sign_in() {
    #[cfg(target_os = "android")]
    {
        let _ = with_activity(|env, activity| {
            use jni::objects::JValue;
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            env.call_static_method(class, "closeWeb", "(Landroid/app/NativeActivity;)V", &[JValue::Object(activity)])?;
            Ok(())
        });
    }
    #[cfg(target_os = "ios")]
    ios::web_close();
}

// ---------------- the camera on the phones (Android: CamCapture.java; iOS: AVCaptureSession) ------

// iOS: the camera lives in the Objective-C glue (AVCaptureSession hands over JPEG frames, exactly as
// Android's CamCapture does). These wrap the FFI into the same shapes Android exposes, so media.rs
// drives both phones with one code path.
#[cfg(target_os = "ios")]
pub fn cam_list() -> Vec<(String, String)> { ios::cam_list() }
#[cfg(target_os = "ios")]
pub fn cam_start(id: &str) -> Result<u32, String> {
    let r = ios::cam_start(id);
    if r == "permission" { return Err("Allow Anarchia to use the camera (iOS asks now), then turn the camera on again.".into()); }
    if let Some(e) = r.strip_prefix("error: ") { return Err(e.to_string()); }
    Ok(r.split('|').next().and_then(|d| d.parse().ok()).unwrap_or(0))
}
#[cfg(target_os = "ios")]
pub fn cam_take() -> Option<Vec<u8>> { ios::cam_take() }
#[cfg(target_os = "ios")]
pub fn cam_error() -> Option<String> { ios::cam_error() }
#[cfg(target_os = "ios")]
pub fn cam_stop() { ios::cam_stop() }

/// Cameras: (Android's id, "Front camera" / "Back camera").
#[cfg(target_os = "android")]
pub fn cam_list() -> Vec<(String, String)> {
    with_activity(|env, activity| {
        use jni::objects::{JObjectArray, JString, JValue};
        let class = load_class(env, activity, "org.anarchia.app.CamCapture")?;
        let arr: JObjectArray = env.call_static_method(class, "list", "(Landroid/content/Context;)[Ljava/lang/String;", &[JValue::Object(activity)])?.l()?.into();
        let n = env.get_array_length(&arr)?;
        let mut out = vec![];
        for i in 0..n {
            let el = JString::from(env.get_object_array_element(&arr, i)?);
            let s: String = env.get_string(&el)?.into();
            if let Some((id, name)) = s.split_once('|') { out.push((id.to_string(), name.to_string())); }
        }
        Ok(out)
    }).unwrap_or_default()
}
/// Start the camera (`id` "" = the front one). Ok(how many degrees to turn frames clockwise).
#[cfg(target_os = "android")]
pub fn cam_start(id: &str) -> Result<u32, String> {
    let r = with_activity(|env, activity| {
        use jni::objects::{JString, JValue};
        let class = load_class(env, activity, "org.anarchia.app.CamCapture")?;
        let i = env.new_string(id)?;
        let s = env.call_static_method(class, "start", "(Landroid/app/Activity;Ljava/lang/String;)Ljava/lang/String;", &[JValue::Object(activity), JValue::Object(&i)])?.l()?;
        Ok(String::from(env.get_string(&JString::from(s))?))
    }).map_err(|e| e.to_string())?;
    if r == "permission" { return Err("Allow Anarchia to use the camera (Android asks now), then turn the camera on again.".into()); }
    if let Some(e) = r.strip_prefix("error: ") { return Err(e.to_string()); }
    Ok(r.split('|').next().and_then(|d| d.parse().ok()).unwrap_or(0))
}
/// The newest frame (JPEG), if there's a new one.
#[cfg(target_os = "android")]
pub fn cam_take() -> Option<Vec<u8>> {
    with_activity(|env, activity| {
        let class = load_class(env, activity, "org.anarchia.app.CamCapture")?;
        let b = env.call_static_method(class, "take", "()[B", &[])?.l()?;
        if b.is_null() { return Ok(None); }
        Ok(Some(env.convert_byte_array(jni::objects::JByteArray::from(b))?))
    }).ok().flatten()
}
/// A problem with the camera since it started.
#[cfg(target_os = "android")]
pub fn cam_error() -> Option<String> {
    with_activity(|env, activity| {
        use jni::objects::JString;
        let class = load_class(env, activity, "org.anarchia.app.CamCapture")?;
        let s = env.call_static_method(class, "error", "()Ljava/lang/String;", &[])?.l()?;
        let e: String = env.get_string(&JString::from(s))?.into();
        Ok((!e.is_empty()).then_some(e))
    }).ok().flatten()
}
#[cfg(target_os = "android")]
pub fn cam_stop() {
    let _ = with_activity(|env, activity| {
        let class = load_class(env, activity, "org.anarchia.app.CamCapture")?;
        env.call_static_method(class, "stop", "()V", &[])?;
        Ok(())
    });
}

// ---------------- sharing the screen on Android (ShareService.java) ----------------

/// Ask Android to share the screen (it shows its own prompt).
#[cfg(target_os = "android")]
pub fn screen_request() {
    let _ = with_activity(|env, activity| {
        use jni::objects::JValue;
        let class = load_class(env, activity, "org.anarchia.app.ShareService")?;
        env.call_static_method(class, "request", "(Landroid/app/Activity;)V", &[JValue::Object(activity)])?;
        Ok(())
    });
}
/// "asking", "running", "denied", "error: ..." or "" (stopped).
#[cfg(target_os = "android")]
pub fn screen_state() -> String {
    with_activity(|env, activity| {
        let class = load_class(env, activity, "org.anarchia.app.ShareService")?;
        let s = env.call_static_method(class, "state", "()Ljava/lang/String;", &[])?.l()?;
        Ok(String::from(env.get_string(&jni::objects::JString::from(s))?))
    }).unwrap_or_default()
}
#[cfg(target_os = "android")]
pub fn screen_take() -> Option<Vec<u8>> {
    with_activity(|env, activity| {
        let class = load_class(env, activity, "org.anarchia.app.ShareService")?;
        let b = env.call_static_method(class, "take", "()[B", &[])?.l()?;
        if b.is_null() { return Ok(None); }
        Ok(Some(env.convert_byte_array(jni::objects::JByteArray::from(b))?))
    }).ok().flatten()
}
#[cfg(target_os = "android")]
pub fn screen_stop() {
    let _ = with_activity(|env, activity| {
        use jni::objects::JValue;
        let class = load_class(env, activity, "org.anarchia.app.ShareService")?;
        env.call_static_method(class, "stop", "(Landroid/content/Context;)V", &[JValue::Object(activity)])?;
        Ok(())
    });
}

/// Phones: open a page in Anarchia's own web window (players, links). Desktop: not used.
#[cfg(target_os = "android")]
pub fn open_web(url: &str) {
    let _ = with_activity(|env, activity| {
        use jni::objects::JValue;
        let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
        let u = env.new_string(url)?;
        env.call_static_method(class, "showWeb", "(Landroid/app/NativeActivity;Ljava/lang/String;)V", &[JValue::Object(activity), JValue::Object(&u)])?;
        Ok(())
    });
}
#[cfg(target_os = "ios")]
pub fn open_web(url: &str) { ios::web_open(url); }
/// Phones: is Anarchia's web window open?
#[cfg(target_os = "android")]
pub fn web_open() -> bool {
    with_activity(|env, activity| {
        let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
        Ok(env.call_static_method(class, "webOpen", "()Z", &[])?.z()?)
    }).unwrap_or(false)
}
#[cfg(target_os = "ios")]
pub fn web_open() -> bool { ios::web_is_open() }

/// The microphone may be used (phones ask at run time; `ask` shows the prompt). Desktop: always.
pub fn mic_allowed(ask: bool) -> bool {
    #[cfg(target_os = "android")]
    {
        return with_activity(|env, activity| {
            use jni::objects::JValue;
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            Ok(env.call_static_method(class, "mic", "(Landroid/app/Activity;Z)Z", &[JValue::Object(activity), JValue::Bool(ask as u8)])?.z()?)
        }).unwrap_or(false);
    }
    #[cfg(target_os = "ios")]
    { return ios::mic(ask); }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    { let _ = ask; true }
}
/// Shown while waiting for the user to allow the microphone (the app retries when they have).
pub const MIC_WAIT: &str = "allow Anarchia to use the microphone (your phone asks now)";

/// The app is on screen (Android: between the activity's onResume and onPause; iOS: between
/// didBecomeActive and didEnterBackground, tracked by the glue). Desktop: always.
pub fn app_visible() -> bool {
    #[cfg(target_os = "android")]
    {
        return with_activity(|env, activity| {
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            Ok(env.call_static_method(class, "isVisible", "()Z", &[])?.z()?)
        }).unwrap_or(false);
    }
    #[cfg(target_os = "ios")]
    { return ios::visible(); }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    { true }
}

/// iOS "on screen" flag, the mirror of Android's isVisible. The Objective-C glue
/// (tools/ios/AnarchiaGlue.m) watches `UIApplication` and, through the `anarchia-ios` crate's FFI,
/// calls `crate::ios_set_foreground`, which keeps this in step. `app_visible()` above reads it.
#[cfg(target_os = "ios")]
pub mod ios {
    //! The iOS side of the platform layer: the `extern "C"` bridge to the Objective-C glue
    //! (`tools/ios/AnarchiaGlue.m`), the structural mirror of Android's JNI calls into Java. The glue
    //! implements each `anarchia_ios_*` function; strings and byte buffers it returns are malloc'd and
    //! freed here with `anarchia_ios_free`.
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::ffi::{CStr, CString};
    use std::path::PathBuf;

    static VISIBLE: AtomicBool = AtomicBool::new(true);
    pub fn visible() -> bool { VISIBLE.load(Ordering::Relaxed) }
    pub fn set_visible(on: bool) { VISIBLE.store(on, Ordering::Relaxed); }

    extern "C" {
        fn anarchia_ios_notify(title: *const libc::c_char, body: *const libc::c_char);
        fn anarchia_ios_mic(ask: bool) -> bool;
        fn anarchia_ios_pick(kind: i32);
        fn anarchia_ios_take_picked() -> *mut libc::c_char;
        fn anarchia_ios_save(name: *const libc::c_char, bytes: *const u8, len: i32) -> *mut libc::c_char;
        fn anarchia_ios_web_open(url: *const libc::c_char);
        fn anarchia_ios_web_close();
        fn anarchia_ios_web_is_open() -> bool;
        fn anarchia_ios_cam_list() -> *mut libc::c_char;
        fn anarchia_ios_cam_start(id: *const libc::c_char) -> *mut libc::c_char;
        fn anarchia_ios_cam_take(out_len: *mut i32) -> *mut u8;
        fn anarchia_ios_cam_stop();
        fn anarchia_ios_cam_error() -> *mut libc::c_char;
        fn anarchia_ios_free(p: *mut libc::c_void);
    }

    /// Take ownership of a malloc'd C string from the glue (copy it out, then free it).
    fn take_string(p: *mut libc::c_char) -> Option<String> {
        if p.is_null() { return None; }
        let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
        unsafe { anarchia_ios_free(p as *mut libc::c_void); }
        Some(s)
    }

    pub fn notify(title: &str, body: &str) {
        if let (Ok(t), Ok(b)) = (CString::new(title), CString::new(body)) {
            unsafe { anarchia_ios_notify(t.as_ptr(), b.as_ptr()); }
        }
    }
    pub fn mic(ask: bool) -> bool { unsafe { anarchia_ios_mic(ask) } }
    pub fn pick(kind: i32) { unsafe { anarchia_ios_pick(kind); } }
    /// None = nothing yet; Some(None) = the user cancelled; Some(Some(path)) = a file in the sandbox.
    pub fn take_picked() -> Option<Option<PathBuf>> {
        let s = take_string(unsafe { anarchia_ios_take_picked() })?;
        Some(if s.is_empty() { None } else { Some(PathBuf::from(s)) })
    }
    pub fn save(name: &str, bytes: &[u8]) -> Option<String> {
        let name = CString::new(name).ok()?;
        take_string(unsafe { anarchia_ios_save(name.as_ptr(), bytes.as_ptr(), bytes.len() as i32) })
    }
    pub fn web_open(url: &str) { if let Ok(u) = CString::new(url) { unsafe { anarchia_ios_web_open(u.as_ptr()); } } }
    pub fn web_close() { unsafe { anarchia_ios_web_close(); } }
    pub fn web_is_open() -> bool { unsafe { anarchia_ios_web_is_open() } }
    pub fn cam_list() -> Vec<(String, String)> {
        let Some(s) = take_string(unsafe { anarchia_ios_cam_list() }) else { return vec![] };
        s.lines().filter_map(|l| l.split_once('|').map(|(a, b)| (a.to_string(), b.to_string()))).collect()
    }
    pub fn cam_start(id: &str) -> String {
        let id = CString::new(id).unwrap_or_default();
        take_string(unsafe { anarchia_ios_cam_start(id.as_ptr()) }).unwrap_or_default()
    }
    pub fn cam_take() -> Option<Vec<u8>> {
        let mut len = 0i32;
        let p = unsafe { anarchia_ios_cam_take(&mut len) };
        if p.is_null() || len <= 0 { return None; }
        let v = unsafe { std::slice::from_raw_parts(p, len as usize).to_vec() };
        unsafe { anarchia_ios_free(p as *mut libc::c_void); }
        Some(v)
    }
    pub fn cam_stop() { unsafe { anarchia_ios_cam_stop(); } }
    pub fn cam_error() -> Option<String> { take_string(unsafe { anarchia_ios_cam_error() }).filter(|s| !s.is_empty()) }
}
