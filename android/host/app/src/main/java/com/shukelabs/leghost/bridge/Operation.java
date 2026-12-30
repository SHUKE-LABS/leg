package com.shukelabs.leghost.bridge;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.SocketTimeoutException;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicLong;

/**
 * One request while it runs: its deadline, its cancellation, and the bytes it moves.
 *
 * <p>The thread of the connection runs the request. {@link #stop} comes from other threads.
 */
public final class Operation {
    private static final int CHUNK_BYTES = 128 * 1024;
    private static final long POLL_MS = 50;

    /** The bytes and the digest of a file that was moved. */
    record Moved(long size, String sha256) {}

    private final Wire wire;
    private final long deadline;
    private final AtomicLong fileBytesSent;
    private final List<Runnable> onStop = new ArrayList<>();
    private Failure stopped;
    private long lastPoll = System.nanoTime();

    Operation(Wire wire, long deadlineNanos, AtomicLong fileBytesSent) {
        this.wire = wire;
        this.deadline = deadlineNanos;
        this.fileBytesSent = fileBytesSent;
    }

    /** Ends the request with {@code why}, unless it ended before. */
    public void stop(Failure why) {
        List<Runnable> hooks;
        synchronized (this) {
            if (stopped != null) {
                return;
            }
            stopped = why;
            hooks = new ArrayList<>(onStop);
        }
        hooks.forEach(Runnable::run);
    }

    /** Runs {@code hook} when the request is stopped, at once when it is already. */
    public void onStop(Runnable hook) {
        synchronized (this) {
            if (stopped == null) {
                onStop.add(hook);
                return;
            }
        }
        hook.run();
    }

    /** Fails when the request is over. */
    public void check() throws Failure {
        long now = System.nanoTime();
        if (now - deadline >= 0) {
            stop(Failure.timeout());
        } else if (now - lastPoll >= TimeUnit.MILLISECONDS.toNanos(POLL_MS)) {
            lastPoll = now;
            if (wire.isGone()) {
                stop(Failure.cancelled());
            }
        }
        synchronized (this) {
            if (stopped != null) {
                throw stopped;
            }
        }
    }

    /** Waits for an answer of the user while the request goes on. */
    public <T> T await(Future<T> answer) throws Failure {
        while (true) {
            check();
            try {
                return answer.get(POLL_MS, TimeUnit.MILLISECONDS);
            } catch (TimeoutException waiting) {
                // Look at the clock and at the guest again.
            } catch (ExecutionException error) {
                if (error.getCause() instanceof Failure failure) {
                    throw failure;
                }
                throw Failure.ioFailure("the host failed");
            } catch (InterruptedException error) {
                Thread.currentThread().interrupt();
                throw Failure.cancelled();
            }
        }
    }

    /**
     * Sends a file to the guest.
     *
     * <p>A source that ends early still fills the announced size, so the guest gets the reason
     * and drops the file, as no {@code ok} follows.
     */
    Moved sendFile(String copyId, String name, InputStream source, long size) throws Failure {
        Map<String, Object> header = new LinkedHashMap<>();
        header.put("copy_id", copyId);
        header.put("name", name);
        header.put("size_bytes", size);
        MessageDigest digest = Digests.sha256();
        byte[] chunk = new byte[CHUNK_BYTES];
        Failure broken = null;
        try {
            wire.send(Map.of("download", header));
            long left = size;
            while (left > 0) {
                check();
                int wanted = (int) Math.min(left, chunk.length);
                int count = wanted;
                if (broken == null) {
                    try {
                        count = source.read(chunk, 0, wanted);
                    } catch (IOException error) {
                        count = -1;
                    }
                    if (count < 0) {
                        broken = Failure.ioFailure("the file could not be read to its end");
                        chunk = new byte[CHUNK_BYTES];
                        count = wanted;
                    }
                }
                digest.update(chunk, 0, count);
                wire.write(chunk, count);
                fileBytesSent.addAndGet(count);
                left -= count;
            }
        } catch (IOException error) {
            check();
            throw Failure.cancelled();
        }
        if (broken != null) {
            throw broken;
        }
        return new Moved(size, Digests.hex(digest.digest()));
    }

    /**
     * Takes the file of the guest and checks it against the digest the guest sends.
     *
     * <p>A copy that cannot be written still takes every byte, as the guest reads no answer
     * before it sent them.
     */
    Moved receiveFile(OutputStream target, long size) throws Failure {
        MessageDigest digest = Digests.sha256();
        byte[] chunk = new byte[CHUNK_BYTES];
        String sha256;
        Failure broken = null;
        try {
            wire.send(Map.of("upload", Map.of()));
            // A read ends often enough to see the deadline.
            wire.setTimeout((int) POLL_MS);
            for (long left = size; left > 0; ) {
                checkTime();
                int count;
                try {
                    count = wire.read(chunk, (int) Math.min(left, chunk.length));
                } catch (SocketTimeoutException silent) {
                    continue;
                }
                digest.update(chunk, 0, count);
                try {
                    if (broken == null) {
                        target.write(chunk, 0, count);
                    }
                } catch (IOException error) {
                    broken = writeFailure(error);
                }
                left -= count;
            }
            wire.setTimeout((int) Math.max(1, millisLeft()));
            sha256 = Digests.hex(digest.digest());
            Object trailer = Json.parse(wire.receive());
            if (!Map.of("sha256", sha256).equals(trailer)) {
                throw Failure.protocol("the digest of the guest does not match its bytes");
            }
        } catch (IOException | IllegalArgumentException error) {
            checkTime();
            throw Failure.cancelled();
        }
        if (broken != null) {
            throw broken;
        }
        return new Moved(size, sha256);
    }

    /** Copies a stream of unknown length. */
    long copy(InputStream source, OutputStream target) throws Failure {
        byte[] chunk = new byte[CHUNK_BYTES];
        long size = 0;
        while (true) {
            check();
            int count;
            try {
                count = source.read(chunk);
            } catch (IOException error) {
                check();
                throw Failure.ioFailure("the file could not be read to its end");
            }
            if (count < 0) {
                return size;
            }
            size += count;
            checkSize(size);
            try {
                target.write(chunk, 0, count);
            } catch (IOException error) {
                throw writeFailure(error);
            }
        }
    }

    /** The digest of a stream, or null when it does not hold {@code size} bytes. */
    String digest(InputStream source, long size) throws Failure, IOException {
        MessageDigest digest = Digests.sha256();
        byte[] chunk = new byte[CHUNK_BYTES];
        for (int count; (count = source.read(chunk)) >= 0; size -= count) {
            check();
            digest.update(chunk, 0, count);
        }
        return size == 0 ? Digests.hex(digest.digest()) : null;
    }

    static void checkSize(long size) throws Failure {
        if (size > Validation.MAX_TRANSFER_BYTES) {
            throw Failure.error("size_limit", "the file is larger than 256 MiB");
        }
    }

    /** A write that failed, with a reason of its own for a full device. */
    static Failure writeFailure(IOException error) {
        String text = String.valueOf(error.getMessage());
        return text.contains("ENOSPC") || text.contains("No space left")
                ? Failure.error("insufficient_space", "the device has no space for the copy")
                : Failure.ioFailure("the copy could not be written");
    }

    private long millisLeft() {
        return TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime());
    }

    /** As {@link #check}, while the guest is sending. */
    private void checkTime() throws Failure {
        lastPoll = System.nanoTime();
        check();
    }
}
