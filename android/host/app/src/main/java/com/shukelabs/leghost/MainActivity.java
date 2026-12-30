package com.shukelabs.leghost;

import android.Manifest;
import android.app.Activity;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.PersistableBundle;
import android.provider.Settings;
import android.view.View;
import android.widget.Button;
import android.widget.TextView;
import com.shukelabs.leghost.bridge.Listener;

/** Starts and stops the bridge, and shows the pairing code and the last requests. */
public final class MainActivity extends Activity {
    private static final long REFRESH_MS = 1_000;

    private final Handler handler = new Handler(Looper.getMainLooper());
    private final Runnable refresh = this::refresh;
    private HostApp app;
    private TextView status;
    private Button toggle;
    private TextView notificationsText;
    private Button notificationsButton;
    private TextView code;
    private TextView log;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        app = (HostApp) getApplication();
        Views views = new Views(this);
        status = views.text("");
        toggle = views.button(R.string.start, this::toggle);
        notificationsText = views.text("");
        notificationsButton = views.button(R.string.notifications_settings, () ->
                startActivity(new Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                        .putExtra(Settings.EXTRA_APP_PACKAGE, getPackageName())));
        views.title(getString(R.string.pairing_title));
        views.text(getString(R.string.pairing_help));
        code = views.text(app.pairing().code());
        code.setTextIsSelectable(true);
        views.button(R.string.pairing_copy, this::copyCode);
        views.button(R.string.pairing_new, this::renewCode);
        views.text(getString(R.string.pairing_new_help));
        views.title(getString(R.string.log_title));
        log = views.text("");
    }

    @Override
    protected void onStart() {
        super.onStart();
        refresh();
    }

    @Override
    protected void onStop() {
        handler.removeCallbacks(refresh);
        super.onStop();
    }

    private void refresh() {
        Listener listener = BridgeService.listener();
        if (listener != null) {
            update(status, getString(R.string.bridge_running, listener.fileBytesSent()));
        } else if (BridgeService.error() != null) {
            update(status, getString(R.string.bridge_failed, BridgeService.error()));
        } else {
            update(status, getString(R.string.bridge_stopped));
        }
        update(toggle, getString(listener == null ? R.string.start : R.string.stop));
        int notifications = app.canNotify() && !app.mayBeSilenced() ? View.GONE : View.VISIBLE;
        update(notificationsText, getString(app.canNotify() ? R.string.notifications_silenced
                : R.string.notifications_off));
        notificationsText.setVisibility(notifications);
        notificationsButton.setVisibility(notifications);
        update(log, app.log());
        handler.removeCallbacks(refresh);
        handler.postDelayed(refresh, REFRESH_MS);
    }

    /** Sets a text that changed. The same text again would disturb a screen reader. */
    private static void update(TextView view, String text) {
        if (!text.contentEquals(view.getText())) {
            view.setText(text);
        }
    }

    private void toggle() {
        if (BridgeService.listener() != null) {
            BridgeService.stop(this);
            return;
        }
        // The bridge also runs when the user refuses; the screen then says what does not work.
        if (Build.VERSION.SDK_INT >= 33
                && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                        != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] {Manifest.permission.POST_NOTIFICATIONS}, 0);
        }
        BridgeService.start(this);
    }

    private void copyCode() {
        ClipData clip = ClipData.newPlainText(getString(R.string.pairing_title), code.getText());
        PersistableBundle extras = new PersistableBundle();
        extras.putBoolean(Build.VERSION.SDK_INT >= 33 ? ClipDescription.EXTRA_IS_SENSITIVE
                : "android.content.extra.IS_SENSITIVE", true);
        clip.getDescription().setExtras(extras);
        getSystemService(ClipboardManager.class).setPrimaryClip(clip);
    }

    private void renewCode() {
        BridgeService.stop(this);
        code.setText(app.renewPairing().code());
    }
}
