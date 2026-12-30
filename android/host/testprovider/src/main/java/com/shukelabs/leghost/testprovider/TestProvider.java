package com.shukelabs.leghost.testprovider;

import android.database.Cursor;
import android.database.MatrixCursor;
import android.os.CancellationSignal;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;
import android.util.Log;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.OutputStream;

/**
 * A folder that takes new files and cannot delete them, with documents that misbehave.
 *
 * <p>{@code small} comes through a pipe, {@code huge} never ends, {@code stalled} stops after its
 * first bytes, and {@code gone} was deleted after it was listed. Every created document is logged.
 */
public final class TestProvider extends DocumentsProvider {
    private static final String TAG = "LegTestProvider";
    private static final String FOLDER = "folder";
    private static final String[] ROOT_COLUMNS = {
        Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_FLAGS,
        Root.COLUMN_ICON,
    };
    private static final String[] COLUMNS = {
        Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
        Document.COLUMN_FLAGS, Document.COLUMN_SIZE,
    };

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Cursor queryRoots(String[] projection) {
        MatrixCursor roots = new MatrixCursor(ROOT_COLUMNS);
        roots.addRow(new Object[] {"root", FOLDER, "Leg test provider",
            Root.FLAG_SUPPORTS_CREATE | Root.FLAG_SUPPORTS_IS_CHILD | Root.FLAG_LOCAL_ONLY,
            android.R.drawable.ic_menu_save});
        return roots;
    }

    private static MatrixCursor documents(String... ids) {
        MatrixCursor documents = new MatrixCursor(COLUMNS);
        for (String id : ids) {
            boolean folder = id.equals(FOLDER);
            documents.addRow(new Object[] {id, folder ? "Folder without delete" : id + ".txt",
                folder ? Document.MIME_TYPE_DIR : "text/plain",
                folder ? Document.FLAG_DIR_SUPPORTS_CREATE : 0, null});
        }
        return documents;
    }

    @Override
    public Cursor queryDocument(String id, String[] projection) {
        return documents(id);
    }

    @Override
    public Cursor queryChildDocuments(String id, String[] projection, String order) {
        return documents("small", "huge", "stalled", "gone");
    }

    @Override
    public boolean isChildDocument(String parent, String id) {
        return true;
    }

    @Override
    public String createDocument(String parent, String type, String name) {
        Log.i(TAG, "created a document");
        return "small";
    }

    @Override
    public ParcelFileDescriptor openDocument(String id, String mode, CancellationSignal signal)
            throws FileNotFoundException {
        if (id.equals("gone") || !mode.equals("r")) {
            throw new FileNotFoundException(id);
        }
        return openPipeHelper(null, null, null, null, (output, uri, type, options, args) -> {
            byte[] chunk = new byte[64 * 1024];
            try (OutputStream out = new ParcelFileDescriptor.AutoCloseOutputStream(output)) {
                if (id.equals("small")) {
                    out.write("from a pipe\n".getBytes());
                    return;
                }
                out.write(chunk);
                if (id.equals("stalled")) {
                    out.flush();
                    Thread.sleep(60_000);
                }
                while (id.equals("huge")) {
                    out.write(chunk);
                }
            } catch (IOException | InterruptedException closed) {
                Log.i(TAG, "the reader left");
            }
        });
    }
}
