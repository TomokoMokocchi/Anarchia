//! Android entry points: the NativeActivity loads libanarchia.so and calls `android_main`; the
//! 15-minute background job (CheckJob.java) calls `nativeCheck`.
#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: reaper_desktop::AndroidApp) { reaper_desktop::android_main(app) }

/// `static native void nativePaused()` in org.anarchia.app.AnarchiaActivity: the app went to the background.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_org_anarchia_app_AnarchiaActivity_nativePaused(_env: jni::JNIEnv, _class: jni::objects::JClass) {
    let _ = std::panic::catch_unwind(reaper_desktop::android_paused);
}

/// `static native String[] nativeCheck(String dataDir)` in org.anarchia.app.CheckJob: title, body, ...
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_org_anarchia_app_CheckJob_nativeCheck<'a>(mut env: jni::JNIEnv<'a>, _class: jni::objects::JClass<'a>, dir: jni::objects::JString<'a>) -> jni::sys::jobjectArray {
    let dir: String = env.get_string(&dir).map(|s| s.into()).unwrap_or_default();
    let notes = std::panic::catch_unwind(|| reaper_desktop::android_bg_check(std::path::PathBuf::from(dir))).unwrap_or_default();
    let flat: Vec<String> = notes.into_iter().flat_map(|(t, b)| [t, b]).collect();
    let Ok(cls) = env.find_class("java/lang/String") else { return std::ptr::null_mut() };
    let Ok(arr) = env.new_object_array(flat.len() as i32, cls, jni::objects::JObject::null()) else { return std::ptr::null_mut() };
    for (i, s) in flat.iter().enumerate() { if let Ok(js) = env.new_string(s) { let _ = env.set_object_array_element(&arr, i as i32, js); } }
    arr.into_raw()
}
