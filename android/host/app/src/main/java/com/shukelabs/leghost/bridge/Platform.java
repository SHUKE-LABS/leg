package com.shukelabs.leghost.bridge;

import java.io.Closeable;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.time.Instant;
import java.util.List;

/**
 * What Android gives the capabilities.
 *
 * <p>No method takes a URI, a path, or an Intent, and none returns one: a value of the guest
 * cannot reach an Intent, and a native name cannot reach an answer.
 */
public interface Platform {
    /** Whether this app may read the videos of the library. */
    enum Access { NONE, LIMITED, FULL }

    /** What the system returned for a permission request. */
    enum Decision { ANSWERED, NONE }

    /** A video, with the metadata Android has. A value that is missing is -1. */
    record Video(long id, String name, long durationMs, Instant createdAt, long width,
            long height, long size) {}

    /** What a screen shows before a file moves. */
    record Review(String operation, String file, long size, String destination) {}

    /** The bytes of a document. */
    interface Source extends Closeable {
        /** The size of a regular file; -1 when the bytes come through a pipe. */
        long size();

        InputStream stream();
    }

    /** A file the user picked. */
    interface Document {
        String name() throws Failure;

        String contentType() throws Failure;

        Source open(Operation operation) throws Failure;
    }

    /** A folder the user picked. */
    interface Folder {
        /** Whether its provider can delete and rename what this app creates. */
        boolean isSupported();

        /** Where the folder is, for the user to read. The guest never gets it. */
        String path();

        boolean contains(String name) throws Failure;

        NewDocument create(String name) throws Failure;
    }

    /** A document this app created in the folder. */
    interface NewDocument {
        /** Whether the provider deletes and renames this very document. */
        boolean isReplaceable() throws Failure;

        OutputStream write() throws IOException;

        /** Makes what was written durable, and closes it. */
        void sync(OutputStream out) throws IOException;

        InputStream read() throws IOException;

        /** Gives the document its last name. False when the provider chose another one. */
        boolean rename(String name) throws Failure;

        /** Whether the document is gone. */
        boolean delete();
    }

    /** The screen of one request. */
    interface Screen extends AutoCloseable {
        /** Returns when the user allows the operation. */
        void confirm(Review review) throws Failure;

        Decision requestMedia() throws Failure;

        Document pickFile() throws Failure;

        Folder pickFolder() throws Failure;

        /** Shows that the file is on its way, with a way to cancel. */
        void showProgress();

        @Override
        void close();
    }

    Access mediaAccess();

    /** Every video of the library that this app may read. */
    List<Video> videos(Operation operation) throws Failure;

    /** The video now, or null when it is gone. */
    Video video(long id, Operation operation) throws Failure;

    Source open(Video video, Operation operation) throws Failure;

    /** Fails at once with {@code picker_unavailable} when no screen can reach the user. */
    void checkScreen() throws Failure;

    Screen openScreen(Operation operation) throws Failure;

    /** The content type the system has for the extension of a file name, or null. */
    String contentTypeOf(String name);

    /** A new, empty file for bytes that wait for their check. */
    Staging stage() throws Failure;

    /** A private file that is gone after {@code close}. */
    interface Staging extends Closeable {
        OutputStream write() throws IOException;

        InputStream read() throws IOException;
    }
}
