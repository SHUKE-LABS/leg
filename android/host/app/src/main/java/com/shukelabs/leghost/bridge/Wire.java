package com.shukelabs.leghost.bridge;

import java.io.Closeable;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.StandardCharsets;
import java.util.Map;
import java.util.concurrent.TimeUnit;

/**
 * One connection of the guest.
 *
 * <p>The lines are described in {@code src/bridge/loopback.rs}. A line without a valid proof
 * ends the connection without an answer.
 */
final class Wire implements Closeable {
    private static final int MAX_LINE_BYTES = 64 * 1024;

    private final Socket socket;
    private final InputStream in;
    private final OutputStream out;
    private final byte[] secret;
    private final String challenge = Digests.hex(Digests.random(32));
    private final byte[] buffer = new byte[MAX_LINE_BYTES];
    private int start;
    private int end;
    private long sent;
    private long received;

    Wire(Socket socket, byte[] secret) throws IOException {
        this.socket = socket;
        this.secret = secret;
        in = socket.getInputStream();
        out = socket.getOutputStream();
        socket.setTcpNoDelay(true);
    }

    /** Opens the exchange. */
    void greet() throws IOException {
        writeLine(Json.write(Map.of("leg_bridge", 1, "challenge", challenge)));
    }

    private void writeLine(String line) throws IOException {
        out.write((line + "\n").getBytes(StandardCharsets.UTF_8));
        out.flush();
    }

    void send(Map<String, ?> message) throws IOException {
        String body = Json.write(message);
        writeLine(Digests.proof(secret, "host", sent++, challenge, body) + " " + body);
    }

    /** Reads the body of the next line and checks its proof. */
    String receive() throws IOException {
        int length = 0;
        while (true) {
            while (start + length < end && buffer[start + length] != '\n') {
                length++;
            }
            if (start + length < end) {
                break;
            }
            if (start > 0) {
                System.arraycopy(buffer, start, buffer, 0, length);
                start = 0;
                end = length;
            }
            if (end == buffer.length) {
                throw new IOException("the line is larger than the limit");
            }
            int count = in.read(buffer, end, buffer.length - end);
            if (count < 0) {
                throw new IOException("the guest closed the connection");
            }
            end += count;
        }
        String line;
        try {
            line = StandardCharsets.UTF_8.newDecoder()
                    .decode(ByteBuffer.wrap(buffer, start, length)).toString();
        } catch (CharacterCodingException error) {
            throw new IOException("the line is not text", error);
        }
        start += length + 1;
        int space = line.indexOf(' ');
        String body = line.substring(space + 1);
        String expected = Digests.proof(secret, "guest", received++, challenge, body);
        if (space < 0 || !Digests.equal(line.substring(0, space), expected)) {
            throw new IOException("the line has no valid proof");
        }
        return body;
    }

    /** Reads some bytes of a file, at most {@code length}. */
    int read(byte[] chunk, int length) throws IOException {
        if (start < end) {
            int count = Math.min(length, end - start);
            System.arraycopy(buffer, start, chunk, 0, count);
            start += count;
            return count;
        }
        int count = in.read(chunk, 0, length);
        if (count < 0) {
            throw new IOException("the guest closed the connection");
        }
        return count;
    }

    /** Sends the length of a piece of a file and the piece. */
    void writePiece(byte[] chunk, int length) throws IOException {
        out.write(ByteBuffer.allocate(4).putInt(length).array());
        out.write(chunk, 0, length);
    }

    /**
     * Reads and drops what the guest still sends, until it closes or {@code millis} pass.
     *
     * <p>A socket that is closed with unread bytes is reset, and the guest loses the answer.
     */
    void finish(long millis) throws IOException {
        socket.shutdownOutput();
        long end = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(millis);
        byte[] dropped = new byte[MAX_LINE_BYTES];
        do {
            long left = TimeUnit.NANOSECONDS.toMillis(end - System.nanoTime());
            if (left <= 0) {
                return;
            }
            socket.setSoTimeout((int) left);
        } while (in.read(dropped) >= 0);
    }

    /** How long a read waits. */
    void setTimeout(int millis) throws IOException {
        socket.setSoTimeout(millis);
    }

    /**
     * Whether the guest went away.
     *
     * <p>The guest is silent while it waits, so a byte it sends now breaks the protocol, and the
     * exchange ends as well.
     */
    boolean isGone() {
        if (start < end) {
            return true;
        }
        try {
            int before = socket.getSoTimeout();
            socket.setSoTimeout(1);
            try {
                in.read();
                return true;
            } catch (SocketTimeoutException silent) {
                return false;
            } finally {
                socket.setSoTimeout(before);
            }
        } catch (IOException error) {
            return true;
        }
    }

    @Override
    public void close() {
        try {
            socket.close();
        } catch (IOException ignored) {
            // The connection is over either way.
        }
    }
}
