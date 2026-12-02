//! What differs between desktop and Android. File dialogs: `rfd` on desktop; on Android they
//! return nothing for now (Android's own file picker comes later).
#[cfg(not(target_os = "android"))]
pub use rfd::FileDialog;

#[cfg(target_os = "android")]
#[derive(Default)]
pub struct FileDialog;
#[cfg(target_os = "android")]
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
        if let Some(app) = ANDROID_APP.get() { if show { app.show_soft_input(true); } else { app.hide_soft_input(true); } }
    }
}
#[cfg(target_os = "android")]
pub static ANDROID_APP: std::sync::OnceLock<winit::platform::android::activity::AndroidApp> = std::sync::OnceLock::new();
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
fn check_job_class<'a>(env: &mut jni::JNIEnv<'a>, activity: &jni::objects::JObject) -> Result<jni::objects::JClass<'a>, jni::errors::Error> {
    use jni::objects::JValue;
    let loader = env.call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
    let name = env.new_string("org.anarchia.app.CheckJob")?;
    Ok(env.call_method(&loader, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;", &[JValue::Object(&name)])?.l()?.into())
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
        let class = check_job_class(&mut env, &activity)?;
        env.call_static_method(class, "setup", "(Landroid/app/Activity;)V", &[JValue::Object(&activity)])?;
        Ok(())
    })();
    if let Err(e) = r { tracing::warn!("background check setup failed: {e}"); }
}
/// A system notification (Android; desktop uses the in-app toast and taskbar flash).
#[cfg(not(target_os = "android"))]
pub fn system_notify(_title: &str, _body: &str) {}
#[cfg(target_os = "android")]
pub fn system_notify(title: &str, body: &str) {
    let r = (|| -> Result<(), jni::errors::Error> {
        use jni::objects::{JObject, JValue};
        let ctx = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }?;
        let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
        let mut env = vm.attach_current_thread()?;
        let class = check_job_class(&mut env, &activity)?;
        let (t, b) = (env.new_string(title)?, env.new_string(body)?);
        env.call_static_method(class, "post", "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V", &[JValue::Object(&activity), JValue::Object(&t), JValue::Object(&b)])?;
        Ok(())
    })();
    if let Err(e) = r { tracing::warn!("notification failed: {e}"); }
}

/// What to pick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PickKind { AnyFile, Image, Camera }
/// Pick a file. Desktop: the dialog answers right away (`Some(Some(path))`, `Some(None)` =
/// cancelled). Android: Android's picker/camera opens and this returns None; the answer comes
/// later from `poll_pick`.
pub fn start_pick(kind: PickKind, title: &str) -> Option<Option<std::path::PathBuf>> {
    #[cfg(not(target_os = "android"))]
    {
        let d = rfd::FileDialog::new().set_title(title);
        let d = if kind == PickKind::AnyFile { d } else { d.add_filter("Images", &["png", "jpg", "jpeg", "webp", "bmp", "gif"]) };
        Some(d.pick_file())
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
/// Android: the picker's answer once it's there (`Some(None)` = cancelled). Desktop: always None.
pub fn poll_pick() -> Option<Option<std::path::PathBuf>> {
    #[cfg(not(target_os = "android"))]
    { None }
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
    #[cfg(not(target_os = "android"))]
    {
        let Some(p) = rfd::FileDialog::new().set_file_name(name).add_filter(what, &[ext]).save_file() else { return Ok(None) };
        std::fs::write(&p, bytes).map_err(|e| e.to_string())?;
        Ok(Some(p.display().to_string()))
    }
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
    #[cfg(not(target_os = "android"))]
    ctx.open_url(eframe::egui::OpenUrl::new_tab(url));
}
/// Close the in-app sign-in window (Android; the sign-in finished).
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
}

// ---------------- the camera on Android (CamCapture.java) ----------------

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

/// Android: open a page in Anarchia's own web window (players, links). Desktop: not used.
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
/// Android: is Anarchia's web window open?
#[cfg(target_os = "android")]
pub fn web_open() -> bool {
    with_activity(|env, activity| {
        let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
        Ok(env.call_static_method(class, "webOpen", "()Z", &[])?.z()?)
    }).unwrap_or(false)
}

/// The microphone may be used (Android asks at run time; `ask` shows its prompt). Desktop: always.
pub fn mic_allowed(ask: bool) -> bool {
    #[cfg(target_os = "android")]
    {
        return with_activity(|env, activity| {
            use jni::objects::JValue;
            let class = load_class(env, activity, "org.anarchia.app.AnarchiaActivity")?;
            Ok(env.call_static_method(class, "mic", "(Landroid/app/Activity;Z)Z", &[JValue::Object(activity), JValue::Bool(ask as u8)])?.z()?)
        }).unwrap_or(false);
    }
    #[cfg(not(target_os = "android"))]
    { let _ = ask; true }
}
/// Shown while waiting for the user to allow the microphone (the app retries when they have).
pub const MIC_WAIT: &str = "allow Anarchia to use the microphone (your phone asks now)";
