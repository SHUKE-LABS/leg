package com.shukelabs.leghost;

import android.content.ContentResolver;
import android.content.Context;
import android.database.Cursor;
import android.net.Uri;
import android.os.CancellationSignal;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.system.StructPollfd;
import com.shukelabs.leghost.bridge.Failure;
import com.shukelabs.leghost.bridge.Operation;
import com.shukelabs.leghost.bridge.Platform;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;

/** The documents the user picked, through the Storage Access Framework. */
final class Documents {
    /**
     * The provider of the device storage. It is the only one an export goes to: it can delete and
     * rename a file, so no partial file has the final name or is left behind.
     */
    private static final String STORAGE_AUTHORITY = "com.android.externalstorage.documents";
    /** The storage of the device, as the picker names it. */
    static final Uri STORAGE_ROOT = DocumentsContract.buildRootUri(STORAGE_AUTHORITY, "primary");

    private final ContentResolver resolver;

    Documents(Context context) {
        resolver = context.getContentResolver();
    }

    /** A call into a provider. */
    private interface Call<T> {
        T run() throws IOException;
    }

    /** Runs a call and turns what a provider may throw into a reason. */
    private static <T> T call(Call<T> call) throws Failure {
        try {
            return call.run();
        } catch (SecurityException error) {
            throw Failure.unavailable("permission_revoked", "the access to the file is gone");
        } catch (IOException | RuntimeException error) {
            throw Failure.ioFailure("the provider of the file could not serve it");
        }
    }

    /** Opens a content URI for reading. A regular file has a size; a pipe has none. */
    static Platform.Source open(ContentResolver resolver, Uri uri, Operation operation)
            throws Failure {
        CancellationSignal cancel = new CancellationSignal();
        operation.onStop(cancel::cancel);
        ParcelFileDescriptor file;
        try {
            file = call(() -> resolver.openFileDescriptor(uri, "r", cancel));
        } catch (Failure failure) {
            operation.check();
            throw failure;
        }
        if (file == null) {
            throw Failure.ioFailure("the provider of the file could not serve it");
        }
        int type;
        long size;
        try {
            var stat = Os.fstat(file.getFileDescriptor());
            type = stat.st_mode & OsConstants.S_IFMT;
            size = stat.st_size;
        } catch (ErrnoException error) {
            type = 0;
            size = 0;
        }
        boolean regular = type == OsConstants.S_IFREG;
        InputStream stream = new ParcelFileDescriptor.AutoCloseInputStream(file);
        if (!regular && type != OsConstants.S_IFIFO && type != OsConstants.S_IFSOCK) {
            closeQuietly(stream);
            throw Failure.denied("invalid_selection", "the picked item is not a file with content");
        }
        InputStream bytes = regular ? stream : new PipeStream(stream, file, operation);
        long knownSize = regular ? size : -1;
        return new Platform.Source() {
            @Override
            public long size() {
                return knownSize;
            }

            @Override
            public InputStream stream() {
                return bytes;
            }

            @Override
            public void close() throws IOException {
                bytes.close();
            }
        };
    }

    private static void closeQuietly(InputStream stream) {
        try {
            stream.close();
        } catch (IOException ignored) {
            // Nothing was read from it.
        }
    }

    /** The stream of a provider that may stop to write: a read ends with the request. */
    private static final class PipeStream extends FilterInputStream {
        private final StructPollfd[] poll = {new StructPollfd()};
        private final Operation operation;

        PipeStream(InputStream in, ParcelFileDescriptor file, Operation operation) {
            super(in);
            this.operation = operation;
            poll[0].fd = file.getFileDescriptor();
            poll[0].events = (short) OsConstants.POLLIN;
        }

        @Override
        public int read(byte[] bytes, int offset, int length) throws IOException {
            try {
                while (Os.poll(poll, 50) == 0) {
                    operation.check();
                }
            } catch (ErrnoException | Failure error) {
                throw new IOException(error);
            }
            return super.read(bytes, offset, length);
        }
    }

    /** The value of a column. A provider may answer with other columns than it was asked for. */
    private static String text(Cursor cursor, String column) {
        int index = cursor.getColumnIndex(column);
        return index < 0 ? null : cursor.getString(index);
    }

    private String queryText(Uri uri, String column) throws Failure {
        return call(() -> {
            try (Cursor cursor = resolver.query(uri, new String[] {column}, null, null, null)) {
                return cursor != null && cursor.moveToFirst() ? text(cursor, column) : null;
            }
        });
    }

    private long queryFlags(Uri uri) throws Failure {
        String flags = queryText(uri, Document.COLUMN_FLAGS);
        return flags == null ? 0 : Long.parseLong(flags);
    }

    Platform.Document document(Uri uri) {
        return new Platform.Document() {
            @Override
            public String name() throws Failure {
                return queryText(uri, Document.COLUMN_DISPLAY_NAME);
            }

            @Override
            public String contentType() throws Failure {
                return call(() -> resolver.getType(uri));
            }

            @Override
            public Platform.Source open(Operation operation) throws Failure {
                if ((queryFlags(uri) & Document.FLAG_VIRTUAL_DOCUMENT) != 0) {
                    throw Failure.denied("invalid_selection",
                            "the picked item is not a file with content");
                }
                return Documents.open(resolver, uri, operation);
            }
        };
    }

    Platform.Folder folder(Uri tree) {
        String folderId = DocumentsContract.getTreeDocumentId(tree);
        return new Platform.Folder() {
            @Override
            public boolean isSupported() {
                return STORAGE_AUTHORITY.equals(tree.getAuthority());
            }

            @Override
            public String path() {
                // The id is "<volume>:<path>", and "primary" is the storage of the device itself.
                return folderId.startsWith("primary:") ? folderId.substring(8) : folderId;
            }

            @Override
            public boolean contains(String name) throws Failure {
                Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, folderId);
                return call(() -> {
                    try (Cursor cursor = resolver.query(children,
                            new String[] {Document.COLUMN_DISPLAY_NAME}, null, null, null)) {
                        if (cursor == null) {
                            throw new IOException("no answer");
                        }
                        while (cursor.moveToNext()) {
                            // Shared storage does not tell names apart by case.
                            if (name.equalsIgnoreCase(text(cursor, Document.COLUMN_DISPLAY_NAME))) {
                                return true;
                            }
                        }
                        return false;
                    }
                });
            }

            @Override
            public Platform.NewDocument create(String name) throws Failure {
                Uri parent = DocumentsContract.buildDocumentUriUsingTree(tree, folderId);
                Uri created = call(() -> DocumentsContract.createDocument(resolver, parent,
                        "application/octet-stream", name));
                if (created == null) {
                    throw Failure.ioFailure("the folder did not take a new file");
                }
                return new Created(created);
            }
        };
    }

    private final class Created implements Platform.NewDocument {
        private Uri uri;

        Created(Uri uri) {
            this.uri = uri;
        }

        @Override
        public boolean isReplaceable() throws Failure {
            long needed = Document.FLAG_SUPPORTS_DELETE | Document.FLAG_SUPPORTS_RENAME;
            return (queryFlags(uri) & needed) == needed;
        }

        private ParcelFileDescriptor open(String mode) throws IOException {
            try {
                ParcelFileDescriptor file = resolver.openFileDescriptor(uri, mode);
                if (file != null) {
                    return file;
                }
            } catch (RuntimeException error) {
                throw new IOException(error);
            }
            throw new FileNotFoundException();
        }

        @Override
        public OutputStream write() throws IOException {
            return new ParcelFileDescriptor.AutoCloseOutputStream(open("w"));
        }

        @Override
        public void sync(OutputStream out) throws IOException {
            ((FileOutputStream) out).getFD().sync();
        }

        @Override
        public InputStream read() throws IOException {
            return new ParcelFileDescriptor.AutoCloseInputStream(open("r"));
        }

        @Override
        public boolean rename(String name) throws Failure {
            // The provider never replaces a file: it takes another free name, and says so.
            Uri renamed = call(() -> DocumentsContract.renameDocument(resolver, uri, name));
            if (renamed != null) {
                uri = renamed;
            }
            return name.equals(queryText(uri, Document.COLUMN_DISPLAY_NAME));
        }

        @Override
        public boolean delete() {
            try {
                return DocumentsContract.deleteDocument(resolver, uri);
            } catch (FileNotFoundException gone) {
                return true;
            } catch (RuntimeException error) {
                return false;
            }
        }
    }
}
