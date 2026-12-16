package org.anarchia.app;

import android.app.Dialog;
import android.app.NativeActivity;
import android.view.KeyEvent;
import android.view.ViewGroup;
import android.webkit.CookieManager;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Button;
import android.widget.LinearLayout;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.provider.MediaStore;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;

/**
 * The app's screen: Android's NativeActivity (it runs libanarchia.so) plus the few things Rust
 * can't do alone: Android's file picker and camera (results arrive here), and saving to Downloads.
 * Picked files are copied into the app's cache; Rust polls takePicked().
 */
public class AnarchiaActivity extends NativeActivity {
    static final int PICK = 41, CAMERA = 42;
    static volatile String picked = null;   // path of the last picked/taken file, until Rust takes it
    static volatile boolean pickDone = false; // a pick finished (picked may be null = cancelled)
    static Uri cameraUri = null;

    @Override
    protected void onCreate(Bundle b) { super.onCreate(b); }

    /** On screen (between onResume and onPause): the app notifies by itself only then. */
    static volatile boolean visible = false;
    @Override protected void onResume() { super.onResume(); visible = true; }
    @Override protected void onPause() {
        visible = false;
        // Save what the background check needs (friends, servers) before Android stops the app.
        try { nativePaused(); } catch (Throwable t) { /* the library isn't loaded yet */ }
        super.onPause();
    }
    static { try { System.loadLibrary("anarchia"); } catch (Throwable t) { } }
    static native void nativePaused();
    @Override protected void onDestroy() { visible = false; super.onDestroy(); }
    public static boolean isVisible() { return visible; }

    /** Open Android's file picker (mime like "image/*" or "* /*" without the space). */
    public static void pick(final NativeActivity a, final String mime) {
        a.runOnUiThread(() -> {
            picked = null; pickDone = false;
            Intent i = new Intent(Intent.ACTION_OPEN_DOCUMENT);
            i.addCategory(Intent.CATEGORY_OPENABLE);
            i.setType(mime);
            try { a.startActivityForResult(i, PICK); } catch (Exception e) { pickDone = true; }
        });
    }

    /** Take a photo with the camera app (for reading a QR code). */
    public static void camera(final NativeActivity a) {
        a.runOnUiThread(() -> {
            picked = null; pickDone = false;
            Intent i = new Intent(MediaStore.ACTION_IMAGE_CAPTURE);
            if (Build.VERSION.SDK_INT >= 29) {
                // Full-size photo into a temporary gallery entry (deleted right after reading it).
                ContentValues v = new ContentValues();
                v.put(MediaStore.Images.Media.DISPLAY_NAME, "anarchia-qr-" + System.currentTimeMillis() + ".jpg");
                v.put(MediaStore.Images.Media.MIME_TYPE, "image/jpeg");
                v.put(MediaStore.Images.Media.IS_PENDING, 0);
                cameraUri = a.getContentResolver().insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, v);
                if (cameraUri != null) i.putExtra(MediaStore.EXTRA_OUTPUT, cameraUri);
            } else { cameraUri = null; }
            try { a.startActivityForResult(i, CAMERA); } catch (Exception e) { pickDone = true; }
        });
    }

    /** The picked file's path once a pick finished: "" = cancelled, null = still waiting. */
    public static String takePicked() {
        if (!pickDone) return null;
        pickDone = false;
        String p = picked; picked = null;
        return p == null ? "" : p;
    }

    @Override
    protected void onActivityResult(int req, int res, Intent data) {
        super.onActivityResult(req, res, data);
        if (req == ShareService.REQ) { ShareService.onResult(this, res, data); return; }
        try {
            if (req == PICK && res == RESULT_OK && data != null && data.getData() != null) {
                picked = copy(this, data.getData(), "picked");
            } else if (req == CAMERA && res == RESULT_OK) {
                if (cameraUri != null) {
                    picked = copy(this, cameraUri, "camera.jpg");
                    getContentResolver().delete(cameraUri, null, null);
                } else if (data != null && data.getExtras() != null && data.getExtras().get("data") instanceof android.graphics.Bitmap) {
                    // Older Android: just the small preview picture.
                    android.graphics.Bitmap bmp = (android.graphics.Bitmap) data.getExtras().get("data");
                    File f = new File(getCacheDir(), "camera.png");
                    try (FileOutputStream o = new FileOutputStream(f)) { bmp.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, o); }
                    picked = f.getAbsolutePath();
                }
            } else if (req == CAMERA && cameraUri != null) {
                getContentResolver().delete(cameraUri, null, null);
            }
        } catch (Exception e) {
            picked = null;
        }
        if (req == PICK || req == CAMERA) pickDone = true;
    }

    static String copy(Context c, Uri u, String name) throws Exception {
        File f = new File(c.getCacheDir(), name);
        try (InputStream in = c.getContentResolver().openInputStream(u); OutputStream out = new FileOutputStream(f)) {
            byte[] buf = new byte[65536];
            int n;
            while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
        }
        return f.getAbsolutePath();
    }

    // ---- in-app sign-in window ----
    // Sign-ins (cloud accounts, Google's picker) finish on Anarchia's own little web server on
    // 127.0.0.1. If they open in the real browser, Android freezes Anarchia in the background and the
    // sign-in hangs. So they open here, over the app, which stays in front.
    static Dialog webDialog = null;

    public static void showWeb(final NativeActivity a, final String url) {
        a.runOnUiThread(() -> {
            closeWebNow();
            final Dialog d = new Dialog(a, android.R.style.Theme_DeviceDefault_NoActionBar);
            LinearLayout col = new LinearLayout(a);
            col.setOrientation(LinearLayout.VERTICAL);
            col.setBackgroundColor(0xFF1E1F22);
            Button close = new Button(a);
            close.setText("Close");
            col.addView(close, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
            final WebView wv = new WebView(a);
            WebSettings s = wv.getSettings();
            s.setJavaScriptEnabled(true);
            s.setDomStorageEnabled(true);
            s.setMediaPlaybackRequiresUserGesture(false); // the Media feed plays as it's scrolled
            // Look like the phone's normal browser (some sign-in pages refuse "embedded" browsers).
            s.setUserAgentString(s.getUserAgentString().replace("; wv", "").replaceAll("Version/[0-9.]+ ", ""));
            CookieManager.getInstance().setAcceptCookie(true);
            CookieManager.getInstance().setAcceptThirdPartyCookies(wv, true);
            wv.setWebViewClient(new WebViewClient()); // every page stays in this window
            col.addView(wv, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));
            d.setContentView(col);
            close.setOnClickListener(v -> d.dismiss());
            d.setOnKeyListener((dlg, code, ev) -> {
                if (code == KeyEvent.KEYCODE_BACK && ev.getAction() == KeyEvent.ACTION_UP) {
                    if (wv.canGoBack()) wv.goBack(); else d.dismiss();
                    return true;
                }
                return false;
            });
            d.setOnDismissListener(x -> { if (webDialog == d) webDialog = null; wv.destroy(); });
            wv.loadUrl(url);
            webDialog = d;
            d.show();
        });
    }
    public static void closeWeb(final NativeActivity a) { a.runOnUiThread(AnarchiaActivity::closeWebNow); }
    static void closeWebNow() { if (webDialog != null) { Dialog d = webDialog; webDialog = null; d.dismiss(); } }
    public static boolean webOpen() { return webDialog != null; }

    /** The microphone (calls, voice channels): true if allowed. If not and `ask`, Android shows
     *  its prompt (the answer arrives later: check again). */
    public static boolean mic(final android.app.Activity a, boolean ask) {
        if (a.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) == android.content.pm.PackageManager.PERMISSION_GRANTED) return true;
        if (ask) a.runOnUiThread(() -> a.requestPermissions(new String[] { android.Manifest.permission.RECORD_AUDIO }, 45));
        return false;
    }

    /** Save a file in Downloads (account exports). Returns where it went, or null. */
    public static String saveDownload(Context c, String name, byte[] bytes) {
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                ContentValues v = new ContentValues();
                v.put(MediaStore.Downloads.DISPLAY_NAME, name);
                v.put(MediaStore.Downloads.MIME_TYPE, "application/octet-stream");
                Uri u = c.getContentResolver().insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, v);
                if (u == null) return null;
                try (OutputStream o = c.getContentResolver().openOutputStream(u)) { o.write(bytes); }
                return "Downloads/" + name;
            }
            File dir = c.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS);
            File f = new File(dir, name);
            try (FileOutputStream o = new FileOutputStream(f)) { o.write(bytes); }
            return f.getAbsolutePath();
        } catch (Exception e) {
            return null;
        }
    }
}
