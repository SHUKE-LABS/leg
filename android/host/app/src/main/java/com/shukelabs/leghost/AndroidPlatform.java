package com.shukelabs.leghost;

import android.content.ContentUris;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.net.Uri;
import android.os.Build;
import android.os.CancellationSignal;
import android.provider.MediaStore;
import android.provider.MediaStore.Video.VideoColumns;
import android.webkit.MimeTypeMap;
import com.shukelabs.leghost.bridge.Failure;
import com.shukelabs.leghost.bridge.Operation;
import com.shukelabs.leghost.bridge.Platform;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.time.Instant;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

/** The videos, documents, and screens of this device. */
final class AndroidPlatform implements Platform {
    private static final String[] COLUMNS = {
        VideoColumns._ID, VideoColumns.DISPLAY_NAME, VideoColumns.DURATION, VideoColumns.DATE_TAKEN,
        VideoColumns.DATE_ADDED, VideoColumns.WIDTH, VideoColumns.HEIGHT, VideoColumns.SIZE,
    };

    private final HostApp app;
    private final Uri library =
            MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL);

    AndroidPlatform(HostApp app) {
        this.app = app;
    }

    @Override
    public Access mediaAccess() {
        return MediaPermission.access(Build.VERSION.SDK_INT,
                name -> app.checkSelfPermission(name) == PackageManager.PERMISSION_GRANTED);
    }

    @Override
    public List<Video> videos(Operation operation) throws Failure {
        return query(library, operation);
    }

    @Override
    public Video video(long id, Operation operation) throws Failure {
        List<Video> videos = query(ContentUris.withAppendedId(library, id), operation);
        return videos == null || videos.isEmpty() ? null : videos.get(0);
    }

    /** The rows of the library, or null when it gave no answer. */
    private List<Video> query(Uri uri, Operation operation) throws Failure {
        CancellationSignal cancel = new CancellationSignal();
        operation.onStop(cancel::cancel);
        try (Cursor cursor = app.getContentResolver().query(uri, COLUMNS, null, cancel)) {
            if (cursor == null) {
                return null;
            }
            List<Video> videos = new ArrayList<>();
            while (cursor.moveToNext()) {
                Instant created = cursor.isNull(3) ? Instant.ofEpochSecond(cursor.getLong(4))
                        : Instant.ofEpochMilli(cursor.getLong(3));
                videos.add(new Video(cursor.getLong(0), cursor.getString(1), number(cursor, 2),
                        created, number(cursor, 5), number(cursor, 6), number(cursor, 7)));
            }
            return videos;
        } catch (SecurityException error) {
            throw Failure.unavailable("permission_revoked", "the video permission was taken away");
        } catch (RuntimeException error) {
            operation.check();
            return null;
        }
    }

    private static long number(Cursor cursor, int column) {
        return cursor.isNull(column) ? -1 : cursor.getLong(column);
    }

    @Override
    public Source open(Video video, Operation operation) throws Failure {
        return Documents.open(app.getContentResolver(),
                ContentUris.withAppendedId(library, video.id()), operation);
    }

    @Override
    public void checkScreen() throws Failure {
        RequestScreen.checkAvailable(app);
    }

    @Override
    public Screen openScreen(Operation operation) throws Failure {
        return RequestScreen.open(app, operation);
    }

    @Override
    public String contentTypeOf(String name) {
        String extension = name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT);
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension);
    }

    private File stagingDirectory() {
        return new File(app.getCacheDir(), "staging");
    }

    /** Removes what a process that was killed left behind. */
    void clearStaging() {
        File[] files = stagingDirectory().listFiles();
        if (files != null) {
            for (File file : files) {
                file.delete();
            }
        }
    }

    @Override
    public Staging stage() throws Failure {
        File file;
        try {
            stagingDirectory().mkdirs();
            file = File.createTempFile("copy", null, stagingDirectory());
        } catch (IOException error) {
            throw Failure.ioFailure("the app could not stage the file");
        }
        return new Staging() {
            @Override
            public OutputStream write() throws IOException {
                return new FileOutputStream(file);
            }

            @Override
            public InputStream read() throws IOException {
                return new FileInputStream(file);
            }

            @Override
            public void close() {
                file.delete();
            }
        };
    }
}
