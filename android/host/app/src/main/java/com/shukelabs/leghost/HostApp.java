package com.shukelabs.leghost;

import android.app.Activity;
import android.app.Application;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.content.SharedPreferences;
import android.os.Bundle;
import com.shukelabs.leghost.bridge.Pairing;
import java.time.LocalTime;
import java.time.temporal.ChronoUnit;
import java.util.ArrayDeque;
import java.util.Deque;
import java.util.Set;
import java.util.concurrent.CopyOnWriteArraySet;

/** The state that outlives a screen: the pairing, the visible activities, and the short log. */
public final class HostApp extends Application {
    static final String CHANNEL_STATUS = "status";
    static final String CHANNEL_REQUESTS = "requests";
    private static final int LOG_LINES = 20;
    private static final String CODE = "code";

    private final Deque<String> log = new ArrayDeque<>();
    private final Set<Activity> resumedActivities = new CopyOnWriteArraySet<>();

    @Override
    public void onCreate() {
        super.onCreate();
        NotificationManager notifications = getSystemService(NotificationManager.class);
        notifications.createNotificationChannel(new NotificationChannel(CHANNEL_STATUS,
                getString(R.string.channel_status), NotificationManager.IMPORTANCE_LOW));
        notifications.createNotificationChannel(new NotificationChannel(CHANNEL_REQUESTS,
                getString(R.string.channel_requests), NotificationManager.IMPORTANCE_HIGH));
        registerActivityLifecycleCallbacks(new ActivityLifecycleCallbacks() {
            @Override
            public void onActivityResumed(Activity activity) {
                resumedActivities.add(activity);
            }

            @Override
            public void onActivityPaused(Activity activity) {
                resumedActivities.remove(activity);
            }

            @Override
            public void onActivityCreated(Activity activity, Bundle state) {}

            @Override
            public void onActivityStarted(Activity activity) {}

            @Override
            public void onActivityStopped(Activity activity) {}

            @Override
            public void onActivitySaveInstanceState(Activity activity, Bundle state) {}

            @Override
            public void onActivityDestroyed(Activity activity) {}
        });
    }

    /**
     * Whether Android lets this app open a screen by itself.
     *
     * <p>A screen that the user leaves is paused at once. It stops later, and Android already
     * blocks a new screen in between.
     */
    boolean isVisible() {
        return resumedActivities.stream().anyMatch(activity -> !activity.isFinishing());
    }

    /** Whether the notification that opens a request reaches the user. */
    boolean canNotify() {
        NotificationManager notifications = getSystemService(NotificationManager.class);
        NotificationChannel channel = notifications.getNotificationChannel(CHANNEL_REQUESTS);
        return notifications.areNotificationsEnabled() && channel != null
                && channel.getImportance() != NotificationManager.IMPORTANCE_NONE;
    }

    /** Whether Do Not Disturb may hide that notification. Android does not say if it does. */
    boolean mayBeSilenced() {
        NotificationManager notifications = getSystemService(NotificationManager.class);
        return notifications.getCurrentInterruptionFilter()
                        != NotificationManager.INTERRUPTION_FILTER_ALL
                && !notifications.getNotificationChannel(CHANNEL_REQUESTS).canBypassDnd();
    }

    Pairing pairing() {
        String code = preferences().getString(CODE, null);
        return code == null ? renewPairing() : Pairing.parse(code);
    }

    Pairing renewPairing() {
        Pairing pairing = Pairing.random();
        preferences().edit().putString(CODE, pairing.code()).apply();
        return pairing;
    }

    private SharedPreferences preferences() {
        return getSharedPreferences("pairing", MODE_PRIVATE);
    }

    /** Remembers how a request ended, without a value of the request. */
    void finished(String capability, String status, String reason) {
        String name = capability.isEmpty() ? "?" : capability;
        String line = LocalTime.now().truncatedTo(ChronoUnit.SECONDS) + "  " + name + "  " + status
                + (reason.isEmpty() ? "" : "/" + reason);
        synchronized (log) {
            log.addFirst(line);
            if (log.size() > LOG_LINES) {
                log.removeLast();
            }
        }
    }

    String log() {
        synchronized (log) {
            return log.isEmpty() ? getString(R.string.log_empty) : String.join("\n", log);
        }
    }
}
