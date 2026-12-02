package org.anarchia.app;

import android.Manifest;
import android.app.Activity;
import android.content.Context;
import android.content.pm.PackageManager;
import android.graphics.ImageFormat;
import android.graphics.Rect;
import android.graphics.YuvImage;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraDevice;
import android.hardware.camera2.CameraManager;
import android.hardware.camera2.CaptureRequest;
import android.media.Image;
import android.media.ImageReader;
import android.os.Handler;
import android.os.HandlerThread;
import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.Collections;

/**
 * The camera for video calls (Camera2). Frames come in as YUV at about 640x480 and are kept as the
 * newest JPEG; Rust takes it with take() about 15 times a second. Only the newest frame is kept, so
 * nothing piles up if the call can't keep up.
 */
public class CamCapture {
    static HandlerThread thread;
    static Handler handler;
    static CameraDevice device;
    static CameraCaptureSession session;
    static ImageReader reader;
    static volatile byte[] latest = null;
    static volatile String error = null;

    /** Cameras as "id|Front camera" / "id|Back camera". */
    public static String[] list(Context c) {
        ArrayList<String> out = new ArrayList<>();
        try {
            CameraManager m = (CameraManager) c.getSystemService(Context.CAMERA_SERVICE);
            for (String id : m.getCameraIdList()) {
                Integer f = m.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING);
                String name = f == null ? "Camera " + id : f == CameraCharacteristics.LENS_FACING_FRONT ? "Front camera" : f == CameraCharacteristics.LENS_FACING_BACK ? "Back camera" : "External camera";
                out.add(id + "|" + name);
            }
        } catch (Exception e) { }
        return out.toArray(new String[0]);
    }

    /** Start (id "" = the front camera, else the first). Returns "rotation|mirrored" or "error: ...",
     *  "permission" if Android still has to ask. */
    public static String start(final Activity a, String wanted) {
        if (a.checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            a.runOnUiThread(() -> a.requestPermissions(new String[] { Manifest.permission.CAMERA }, 43));
            return "permission";
        }
        stop();
        try {
            CameraManager m = (CameraManager) a.getSystemService(Context.CAMERA_SERVICE);
            String id = null;
            for (String c : m.getCameraIdList()) {
                if (!wanted.isEmpty()) { if (c.equals(wanted)) { id = c; break; } continue; }
                Integer f = m.getCameraCharacteristics(c).get(CameraCharacteristics.LENS_FACING);
                if (f != null && f == CameraCharacteristics.LENS_FACING_FRONT) { id = c; break; }
                if (id == null) id = c;
            }
            if (id == null) return "error: no camera";
            CameraCharacteristics ch = m.getCameraCharacteristics(id);
            Integer orient = ch.get(CameraCharacteristics.SENSOR_ORIENTATION);
            Integer facing = ch.get(CameraCharacteristics.LENS_FACING);
            boolean front = facing != null && facing == CameraCharacteristics.LENS_FACING_FRONT;
            thread = new HandlerThread("camera");
            thread.start();
            handler = new Handler(thread.getLooper());
            latest = null; error = null;
            reader = ImageReader.newInstance(640, 480, ImageFormat.YUV_420_888, 3);
            reader.setOnImageAvailableListener(r -> {
                Image img = r.acquireLatestImage();
                if (img == null) return;
                try { latest = toJpeg(img); } catch (Exception e) { } finally { img.close(); }
            }, handler);
            final String camId = id;
            m.openCamera(camId, new CameraDevice.StateCallback() {
                @Override public void onOpened(CameraDevice d) {
                    device = d;
                    try {
                        d.createCaptureSession(Collections.singletonList(reader.getSurface()), new CameraCaptureSession.StateCallback() {
                            @Override public void onConfigured(CameraCaptureSession s) {
                                session = s;
                                try {
                                    CaptureRequest.Builder b = d.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW);
                                    b.addTarget(reader.getSurface());
                                    s.setRepeatingRequest(b.build(), null, handler);
                                } catch (Exception e) { error = "couldn't start the camera: " + e; }
                            }
                            @Override public void onConfigureFailed(CameraCaptureSession s) { error = "the camera couldn't be set up"; }
                        }, handler);
                    } catch (CameraAccessException e) { error = "couldn't start the camera: " + e; }
                }
                @Override public void onDisconnected(CameraDevice d) { d.close(); device = null; error = "the camera was disconnected"; }
                @Override public void onError(CameraDevice d, int code) { d.close(); device = null; error = "camera error " + code; }
            }, handler);
            return (orient == null ? 0 : orient) + "|" + (front ? "1" : "0");
        } catch (SecurityException e) {
            return "permission";
        } catch (Exception e) {
            return "error: " + e;
        }
    }

    /** The newest frame as JPEG (null = nothing new). */
    public static byte[] take() { byte[] f = latest; latest = null; return f; }
    /** A problem since start ("" = none). */
    public static String error() { String e = error; return e == null ? "" : e; }

    public static void stop() {
        try { if (session != null) session.close(); } catch (Exception e) { }
        try { if (device != null) device.close(); } catch (Exception e) { }
        try { if (reader != null) reader.close(); } catch (Exception e) { }
        if (thread != null) thread.quitSafely();
        session = null; device = null; reader = null; thread = null; handler = null; latest = null;
    }

    /** YUV_420_888 -> NV21 -> JPEG. */
    static byte[] toJpeg(Image img) {
        int w = img.getWidth(), h = img.getHeight();
        byte[] nv21 = new byte[w * h * 3 / 2];
        Image.Plane[] p = img.getPlanes();
        // Y
        ByteBuffer y = p[0].getBuffer();
        int yRow = p[0].getRowStride();
        for (int r = 0; r < h; r++) { y.position(r * yRow); y.get(nv21, r * w, w); }
        // V and U interleaved (NV21 = VU)
        ByteBuffer u = p[1].getBuffer(), v = p[2].getBuffer();
        int uvRow = p[1].getRowStride(), uvPix = p[1].getPixelStride();
        int o = w * h;
        for (int r = 0; r < h / 2; r++) {
            for (int c = 0; c < w / 2; c++) {
                int i = r * uvRow + c * uvPix;
                nv21[o++] = v.get(i);
                nv21[o++] = u.get(i);
            }
        }
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        new YuvImage(nv21, ImageFormat.NV21, w, h, null).compressToJpeg(new Rect(0, 0, w, h), 70, out);
        return out.toByteArray();
    }
}
