package com.shukelabs.leghost;

import android.app.Activity;
import android.content.Intent;
import android.os.Build;
import android.os.Bundle;
import android.provider.DocumentsContract;
import android.text.format.Formatter;
import android.widget.ProgressBar;
import com.shukelabs.leghost.bridge.Platform;

/** Shows a request of the guest and hands the answer of the user to {@link RequestScreen}. */
public final class RequestActivity extends Activity {
    private static final int CODE = 1;

    private RequestScreen screen;
    private Views views;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        screen = RequestScreen.attach(getIntent().getIdentifier(), this);
        if (screen == null) {
            finishAndRemoveTask();
            return;
        }
        views = new Views(this);
    }

    @Override
    protected void onPause() {
        dismissWhenFinishing();
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        dismissWhenFinishing();
        super.onDestroy();
    }

    private void dismissWhenFinishing() {
        if (screen != null && isFinishing()) {
            screen.dismiss();
        }
    }

    /** Closes the screen, with a picker that is over it. */
    void end() {
        finishActivity(CODE);
        finishAndRemoveTask();
    }

    void show(RequestScreen.Step step, Platform.Review review) {
        views.clear();
        switch (step) {
            case CONFIRM -> {
                views.title(review.operation());
                views.text(getString(R.string.review_file, visible(review.file())));
                views.text(getString(R.string.review_size,
                        Formatter.formatFileSize(this, review.size())));
                views.text(getString(R.string.review_destination,
                        visible(review.destination())));
                views.button(R.string.allow, () -> {
                    views.clear();
                    screen.answer(true);
                });
                views.button(R.string.deny, screen::refuse);
            }
            case MEDIA_PERMISSION -> {
                views.title(getString(R.string.waiting_permission));
                requestPermissions(MediaPermission.names(Build.VERSION.SDK_INT), CODE);
            }
            case PICK_FILE -> {
                views.title(getString(R.string.waiting_file));
                pick(new Intent(Intent.ACTION_OPEN_DOCUMENT)
                        .addCategory(Intent.CATEGORY_OPENABLE).setType("*/*"));
            }
            case PICK_FOLDER -> {
                views.title(getString(R.string.waiting_folder));
                // The picker would open the last folder again, and Android 11 shows no button to
                // use it there. It starts at the top of the storage of the device instead.
                pick(new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).putExtra(
                        DocumentsContract.EXTRA_INITIAL_URI, Documents.STORAGE_ROOT));
            }
            case COPY -> {
                views.title(getString(R.string.copying));
                views.add(new ProgressBar(this));
                views.button(R.string.cancel, this::finishAndRemoveTask);
            }
            default -> { }
        }
    }

    private void pick(Intent picker) {
        startActivityForResult(picker, CODE);
    }

    /** The text with every character spelled out that is invisible or breaks the line. */
    private static String visible(String name) {
        StringBuilder out = new StringBuilder();
        name.codePoints().forEach(c -> {
            int type = Character.getType(c);
            if (type == Character.FORMAT || type == Character.CONTROL
                    || type == Character.LINE_SEPARATOR || type == Character.PARAGRAPH_SEPARATOR) {
                out.append(String.format("<U+%04X>", c));
            } else {
                out.appendCodePoint(c);
            }
        });
        return out.toString();
    }

    @Override
    public void onRequestPermissionsResult(int code, String[] names, int[] results) {
        if (screen != null) {
            screen.answer(results.length == 0 ? Platform.Decision.NONE : Platform.Decision.ANSWERED);
        }
    }

    @Override
    protected void onActivityResult(int code, int result, Intent data) {
        super.onActivityResult(code, result, data);
        if (screen == null) {
            return;
        }
        if (result == RESULT_OK && data != null && data.getData() != null) {
            screen.answer(data.getData());
        } else {
            screen.dismiss();
            finishAndRemoveTask();
        }
    }
}
