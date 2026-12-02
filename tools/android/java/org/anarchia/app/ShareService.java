package org.anarchia.app;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.Bitmap;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.util.DisplayMetrics;
import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;

/**
 * Sharing the phone's screen in a call. Android asks the user first (request()), then this
 * foreground service ("Anarchia is sharing your screen") captures it through MediaProjection into
 * an ImageReader. Rust takes the newest frame as JPEG with take().
 */
public class ShareService extends Service {
    static final int REQ = 44;
    static volatile String state = "";        // "", "asking", "running", "denied", "error: ..."
    static volatile byte[] latest = null;
    static int resultCode;
    static Intent resultData;
    static MediaProjection projection;
    static VirtualDisplay display;
    static ImageReader reader;
    static HandlerThread thread;

    /** Ask Android for permission to capture the screen. */
    public static void request(final Activity a) {
        state = "asking"; latest = null;
        a.runOnUiThread(() -> {
            try {
                MediaProjectionManager m = (MediaProjectionManager) a.getSystemService(Context.MEDIA_PROJECTION_SERVICE);
                a.startActivityForResult(m.createScreenCaptureIntent(), REQ);
            } catch (Exception e) { state = "error: " + e; }
        });
    }

    /** From the activity: the user's answer. */
    static void onResult(Activity a, int res, Intent data) {
        if (res != Activity.RESULT_OK || data == null) { state = "denied"; return; }
        resultCode = res; resultData = data;
        Intent i = new Intent(a, ShareService.class);
        if (Build.VERSION.SDK_INT >= 26) a.startForegroundService(i); else a.startService(i);
    }

    public static String state() { return state; }
    public static byte[] take() { byte[] f = latest; latest = null; return f; }
    public static void stop(Context c) {
        state = "";
        try { c.stopService(new Intent(c, ShareService.class)); } catch (Exception e) { }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        try {
            NotificationManager nm = (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            Notification.Builder b;
            if (Build.VERSION.SDK_INT >= 26) {
                nm.createNotificationChannel(new NotificationChannel("share", "Screen sharing", NotificationManager.IMPORTANCE_LOW));
                b = new Notification.Builder(this, "share");
            } else { b = new Notification.Builder(this); }
            Notification n = b.setContentTitle("Anarchia is sharing your screen").setSmallIcon(android.R.drawable.ic_menu_share).setOngoing(true).build();
            if (Build.VERSION.SDK_INT >= 29) startForeground(7, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
            else startForeground(7, n);

            MediaProjectionManager m = (MediaProjectionManager) getSystemService(Context.MEDIA_PROJECTION_SERVICE);
            projection = m.getMediaProjection(resultCode, resultData);
            if (projection == null) { state = "error: no permission"; stopSelf(); return START_NOT_STICKY; }
            thread = new HandlerThread("share");
            thread.start();
            Handler h = new Handler(thread.getLooper());
            projection.registerCallback(new MediaProjection.Callback() {
                @Override public void onStop() { state = ""; stopSelf(); }
            }, h);
            DisplayMetrics dm = getResources().getDisplayMetrics();
            // At most 720 pixels tall (sent at the call's screen-share size anyway).
            float k = Math.min(1f, 720f / Math.max(dm.widthPixels, dm.heightPixels));
            int w = Math.max(2, Math.round(dm.widthPixels * k)) & ~1, hgt = Math.max(2, Math.round(dm.heightPixels * k)) & ~1;
            reader = ImageReader.newInstance(w, hgt, PixelFormat.RGBA_8888, 2);
            reader.setOnImageAvailableListener(r -> {
                Image img = r.acquireLatestImage();
                if (img == null) return;
                try {
                    Image.Plane p = img.getPlanes()[0];
                    ByteBuffer buf = p.getBuffer();
                    int rowPx = p.getRowStride() / p.getPixelStride();
                    Bitmap bmp = Bitmap.createBitmap(rowPx, img.getHeight(), Bitmap.Config.ARGB_8888);
                    bmp.copyPixelsFromBuffer(buf);
                    Bitmap crop = Bitmap.createBitmap(bmp, 0, 0, img.getWidth(), img.getHeight());
                    ByteArrayOutputStream out = new ByteArrayOutputStream();
                    crop.compress(Bitmap.CompressFormat.JPEG, 60, out);
                    latest = out.toByteArray();
                } catch (Exception e) { } finally { img.close(); }
            }, h);
            display = projection.createVirtualDisplay("anarchia-share", w, hgt, dm.densityDpi, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, reader.getSurface(), null, h);
            state = "running";
        } catch (Exception e) {
            state = "error: " + e;
            stopSelf();
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        try { if (display != null) display.release(); } catch (Exception e) { }
        try { if (projection != null) projection.stop(); } catch (Exception e) { }
        try { if (reader != null) reader.close(); } catch (Exception e) { }
        if (thread != null) thread.quitSafely();
        display = null; projection = null; reader = null; thread = null; latest = null;
        super.onDestroy();
    }

    @Override public IBinder onBind(Intent i) { return null; }
}
