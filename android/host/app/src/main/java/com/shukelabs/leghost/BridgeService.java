package com.shukelabs.leghost;

import android.app.Notification;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.os.IBinder;
import com.shukelabs.leghost.bridge.Listener;
import java.io.IOException;

/**
 * Keeps the endpoint of the guest open while the guest is on the screen.
 *
 * <p>The user starts it in the app. It is not started again by the system or at boot.
 */
public final class BridgeService extends Service {
    private static final int STATUS_ID = 1;
    private static final String ACTION_STOP = "stop";

    private static volatile Listener listener;
    private static volatile String error;

    static void start(Context context) {
        error = null;
        context.startForegroundService(new Intent(context, BridgeService.class));
    }

    static void stop(Context context) {
        context.stopService(new Intent(context, BridgeService.class));
    }

    /** The endpoint, or null while the bridge is stopped. */
    static Listener listener() {
        return listener;
    }

    /** Why the last start failed, or null. */
    static String error() {
        return error;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            stopSelf();
            return START_NOT_STICKY;
        }
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(STATUS_ID, notification(),
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
        } else {
            startForeground(STATUS_ID, notification());
        }
        if (listener == null) {
            HostApp app = (HostApp) getApplication();
            AndroidPlatform platform = new AndroidPlatform(app);
            platform.clearStaging();
            try {
                listener = new Listener(app.pairing(), platform, app::finished);
            } catch (IOException failure) {
                error = failure.getMessage();
                stopSelf();
            }
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        Listener running = listener;
        listener = null;
        if (running != null) {
            running.close();
        }
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private Notification notification() {
        PendingIntent open = PendingIntent.getActivity(this, 0,
                new Intent(this, MainActivity.class), PendingIntent.FLAG_IMMUTABLE);
        PendingIntent stop = PendingIntent.getService(this, 0,
                new Intent(this, BridgeService.class).setAction(ACTION_STOP),
                PendingIntent.FLAG_IMMUTABLE);
        Icon icon = Icon.createWithResource(this, R.drawable.ic_notification);
        return new Notification.Builder(this, HostApp.CHANNEL_STATUS)
                .setSmallIcon(icon)
                .setContentTitle(getString(R.string.channel_status))
                .setContentText(getString(R.string.status_text))
                .setContentIntent(open)
                .setOngoing(true)
                .addAction(new Notification.Action.Builder(icon, getString(R.string.stop), stop)
                        .build())
                .build();
    }
}
