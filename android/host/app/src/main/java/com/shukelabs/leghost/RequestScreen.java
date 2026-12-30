package com.shukelabs.leghost;

import android.app.Notification;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Intent;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;
import com.shukelabs.leghost.bridge.Failure;
import com.shukelabs.leghost.bridge.Operation;
import com.shukelabs.leghost.bridge.Platform;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;

/**
 * The screen of one request, from the thread of the request.
 *
 * <p>{@link RequestActivity} shows the step that is set here. The two meet on the main thread.
 */
final class RequestScreen implements Platform.Screen {
    /** What the screen shows. The Intent of a picker depends on this alone. */
    enum Step { WAIT, CONFIRM, MEDIA_PERMISSION, PICK_FILE, PICK_FOLDER, COPY }

    private static final int REQUEST_ID = 2;
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    /** The screen that is open. One request runs at a time. */
    private static volatile RequestScreen current;

    private final String id = UUID.randomUUID().toString();
    private final HostApp app;
    private final Operation operation;
    private final CompletableFuture<Void> attached = new CompletableFuture<>();
    private volatile CompletableFuture<Object> answer = new CompletableFuture<>();
    // Only the main thread uses these.
    private RequestActivity activity;
    private boolean closed;

    private RequestScreen(HostApp app, Operation operation) {
        this.app = app;
        this.operation = operation;
    }

    static void checkAvailable(HostApp app) throws Failure {
        if (!app.isVisible() && !app.canNotify()) {
            throw Failure.unavailable("picker_unavailable",
                    "the LegHost app cannot show a screen: open it, or turn on its notifications"
                            + " and the channel \"" + app.getString(R.string.channel_requests)
                            + "\" in the Android settings");
        }
    }

    /** Opens the screen, or posts the notification that opens it, and waits for it. */
    static RequestScreen open(HostApp app, Operation operation) throws Failure {
        checkAvailable(app);
        RequestScreen screen = new RequestScreen(app, operation);
        current = screen;
        Intent intent = new Intent(app, RequestActivity.class)
                .setIdentifier(screen.id)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            if (app.isVisible()) {
                app.startActivity(intent);
            } else {
                PendingIntent tap = PendingIntent.getActivity(app, 0, intent,
                        PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_ONE_SHOT);
                app.getSystemService(NotificationManager.class).notify(REQUEST_ID,
                        new Notification.Builder(app, HostApp.CHANNEL_REQUESTS)
                                .setSmallIcon(R.drawable.ic_notification)
                                .setContentTitle(app.getString(R.string.request_title))
                                .setContentText(app.getString(R.string.request_text))
                                .setContentIntent(tap)
                                .setAutoCancel(true)
                                .build());
            }
            operation.await(screen.attached);
            return screen;
        } catch (Failure failure) {
            screen.close();
            throw failure;
        }
    }

    // The side of the request.

    private Object ask(Step step, Platform.Review review) throws Failure {
        CompletableFuture<Object> asked = new CompletableFuture<>();
        answer = asked;
        show(step, review);
        return operation.await(asked);
    }

    private void show(Step step, Platform.Review review) {
        MAIN.post(() -> {
            if (activity != null && !closed) {
                activity.show(step, review);
            }
        });
    }

    @Override
    public void confirm(Platform.Review review) throws Failure {
        ask(Step.CONFIRM, review);
    }

    @Override
    public Platform.Decision requestMedia() throws Failure {
        return (Platform.Decision) ask(Step.MEDIA_PERMISSION, null);
    }

    @Override
    public Platform.Document pickFile() throws Failure {
        return new Documents(app).document((Uri) ask(Step.PICK_FILE, null));
    }

    @Override
    public Platform.Folder pickFolder() throws Failure {
        return new Documents(app).folder((Uri) ask(Step.PICK_FOLDER, null));
    }

    @Override
    public void showProgress() {
        show(Step.COPY, null);
    }

    @Override
    public void close() {
        current = null;
        app.getSystemService(NotificationManager.class).cancel(REQUEST_ID);
        MAIN.post(() -> {
            closed = true;
            if (activity != null) {
                activity.end();
            }
        });
    }

    // The side of the activity, on the main thread.

    /** The open screen with this id, or null when its request is over. */
    static RequestScreen attach(String id, RequestActivity activity) {
        RequestScreen screen = current;
        if (screen == null || !screen.id.equals(id) || screen.closed) {
            return null;
        }
        screen.activity = activity;
        screen.app.getSystemService(NotificationManager.class).cancel(REQUEST_ID);
        screen.attached.complete(null);
        return screen;
    }

    void answer(Object value) {
        answer.complete(value);
    }

    void refuse() {
        answer.completeExceptionally(Failure.denied("user_refused", "the user refused the request"));
    }

    /** The user left the screen. */
    void dismiss() {
        if (!closed) {
            operation.stop(Failure.cancelled());
        }
    }
}
