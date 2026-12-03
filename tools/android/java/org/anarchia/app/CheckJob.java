package org.anarchia.app;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.job.JobInfo;
import android.app.job.JobParameters;
import android.app.job.JobScheduler;
import android.app.job.JobService;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Build;

/**
 * Anarchia's only Java: Android's scheduler runs this about every 15 minutes (with a network) while
 * the app is closed. The check itself is in Rust (libanarchia.so): it looks at friends' cloud files
 * and server bulletins over Tor, without the vault, and says what's new. This class shows that.
 */
public class CheckJob extends JobService {
    static { System.loadLibrary("anarchia"); }

    /** Rust: one background check. Returns title, body, title, body, ... (empty = nothing new). */
    static native String[] nativeCheck(String dataDir);

    // v2: silent channel (no sound, no vibration). A channel's importance is fixed once Android
    // creates it, so switching from the old noisy "messages" channel needs a new id.
    static final String CHANNEL = "messages2";
    static final int JOB_ID = 1;

    @Override
    public boolean onStartJob(final JobParameters params) {
        final Context ctx = this;
        new Thread(() -> {
            try {
                String[] r = nativeCheck(ctx.getFilesDir().getAbsolutePath());
                if (r != null) for (int i = 0; i + 1 < r.length; i += 2) post(ctx, r[i], r[i + 1]);
            } catch (Throwable t) {
                // Never crash the job: try again next time.
            }
            jobFinished(params, false);
        }, "anarchia-check").start();
        return true;
    }

    @Override
    public boolean onStopJob(JobParameters params) { return true; }

    static void channel(Context c) {
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        if (nm == null) return;
        // Drop the old noisy channel so it stops appearing in the app's notification settings.
        try { nm.deleteNotificationChannel("messages"); } catch (Throwable t) { }
        // IMPORTANCE_LOW: shows in the shade and status bar but makes no sound and no heads-up.
        NotificationChannel ch = new NotificationChannel(CHANNEL, "Messages", NotificationManager.IMPORTANCE_LOW);
        ch.enableVibration(false);
        ch.setVibrationPattern(null);
        ch.setSound(null, null);
        nm.createNotificationChannel(ch);
    }

    /** Show a notification (also used by the running app while it's in the background). */
    public static void post(Context c, String title, String body) {
        channel(c);
        if (Build.VERSION.SDK_INT >= 33 && c.checkSelfPermission("android.permission.POST_NOTIFICATIONS") != PackageManager.PERMISSION_GRANTED) return;
        Intent open = c.getPackageManager().getLaunchIntentForPackage(c.getPackageName());
        PendingIntent pi = PendingIntent.getActivity(c, 0, open, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification n = new Notification.Builder(c, CHANNEL)
                .setSmallIcon(android.R.drawable.stat_notify_chat)
                .setContentTitle(title)
                .setContentText(body)
                .setStyle(new Notification.BigTextStyle().bigText(body))
                .setContentIntent(pi)
                .setAutoCancel(true)
                .build();
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        if (nm != null) nm.notify(title.hashCode(), n);
    }

    /** "Keep running in the background" on or off (see SyncService). */
    public static void keepRunning(Context c, boolean on) { if (on) SyncService.start(c); else SyncService.stop(c); }

    /** Is the app exempt from battery optimization (so Android doesn't cut it off while idle)? */
    public static boolean batteryUnrestricted(Context c) {
        android.os.PowerManager pm = c.getSystemService(android.os.PowerManager.class);
        return pm != null && pm.isIgnoringBatteryOptimizations(c.getPackageName());
    }

    /** Ask Android (its own yes/no dialog) to exempt the app from battery optimization. */
    public static void askBattery(Context c) {
        try {
            Intent i = new Intent(android.provider.Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, android.net.Uri.parse("package:" + c.getPackageName()));
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            c.startActivity(i);
        } catch (Exception e) { openAppSettings(c); }
    }

    /** The app's page in Android's settings (battery: "Unrestricted"; some phones have more there). */
    public static void openAppSettings(Context c) {
        try {
            Intent i = new Intent(android.provider.Settings.ACTION_APPLICATION_DETAILS_SETTINGS, android.net.Uri.parse("package:" + c.getPackageName()));
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            c.startActivity(i);
        } catch (Exception e) { }
    }

    /** Called by the app at start: notification channel + permission, and the 15-minute job. */
    public static void setup(final Activity a) {
        channel(a);
        if (Build.VERSION.SDK_INT >= 33 && a.checkSelfPermission("android.permission.POST_NOTIFICATIONS") != PackageManager.PERMISSION_GRANTED) {
            a.runOnUiThread(() -> a.requestPermissions(new String[] { "android.permission.POST_NOTIFICATIONS" }, 7));
        }
        JobScheduler js = a.getSystemService(JobScheduler.class);
        if (js != null && js.getPendingJob(JOB_ID) == null) {
            JobInfo job = new JobInfo.Builder(JOB_ID, new ComponentName(a, CheckJob.class))
                    .setPeriodic(15 * 60 * 1000L)
                    .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                    .setPersisted(true)
                    .build();
            js.schedule(job);
        }
    }
}
