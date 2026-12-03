package org.anarchia.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;

/**
 * "Keep running in the background": a foreground service that keeps the app's process (and so
 * its engine: Tor, friends, servers, calls) alive after the screen is closed, so messages and
 * pings arrive at once instead of with the 15-minute check. It shows a quiet, permanent
 * notification (Android requires one). It does no work itself; the engine runs in Rust.
 *
 * If Android kills the process anyway, the service isn't restarted: the engine needs the
 * passphrase, so the 15-minute check (CheckJob) takes over until the app is opened again.
 */
public class SyncService extends Service {
    static final String CHANNEL = "connection";
    static final int NOTE_ID = 11;

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        NotificationManager nm = getSystemService(NotificationManager.class);
        if (nm != null) {
            NotificationChannel ch = new NotificationChannel(CHANNEL, "Connected in the background", NotificationManager.IMPORTANCE_MIN);
            ch.setShowBadge(false);
            nm.createNotificationChannel(ch);
        }
        Intent open = getPackageManager().getLaunchIntentForPackage(getPackageName());
        PendingIntent pi = PendingIntent.getActivity(this, 1, open, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification n = new Notification.Builder(this, CHANNEL)
                .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
                .setContentTitle("Anarchia is connected")
                .setContentText("Messages and pings arrive right away.")
                .setContentIntent(pi)
                .setOngoing(true)
                .build();
        if (Build.VERSION.SDK_INT >= 34) startForeground(NOTE_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
        else startForeground(NOTE_ID, n);
        // Not sticky: a restarted process has no unlocked engine to keep alive.
        return START_NOT_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) { return null; }

    static void start(Context c) {
        Intent i = new Intent(c, SyncService.class);
        try { if (Build.VERSION.SDK_INT >= 26) c.startForegroundService(i); else c.startService(i); } catch (Exception e) { }
    }
    static void stop(Context c) {
        try { c.stopService(new Intent(c, SyncService.class)); } catch (Exception e) { }
    }
}
