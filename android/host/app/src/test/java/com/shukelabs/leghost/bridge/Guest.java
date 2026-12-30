package com.shukelabs.leghost.bridge;

import java.io.Closeable;
import java.io.DataInputStream;
import java.io.IOException;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.Map;

/** The guest end of one connection, as {@code src/bridge/loopback.rs} speaks it. */
final class Guest implements Closeable {
    private final Socket socket;
    private final DataInputStream in;
    private final byte[] secret;
    private final String challenge;
    private long sent;
    private long received;
    /** The file the host sent. */
    byte[] file;
    /** What a preview or a call with a token answered, as one line. */
    String line;

    Guest(int port, byte[] secret) throws IOException {
        socket = new Socket("127.0.0.1", port);
        socket.setSoTimeout(10_000);
        in = new DataInputStream(socket.getInputStream());
        this.secret = secret;
        challenge = (String) ((Map<?, ?>) Json.parse(readLine())).get("challenge");
    }

    static Map<String, Object> frame(String capability, String input, String token, long timeout) {
        Map<String, Object> frame = new HashMap<>();
        frame.put("version", 1);
        frame.put("request_id", "r-1");
        frame.put("nonce", "n-1");
        frame.put("capability", capability);
        frame.put("input", Json.parse(input));
        frame.put("input_sha256", Digests.sha256(Json.write(Json.parse(input))));
        frame.put("timeout_ms", timeout);
        if (token != null) {
            frame.put("approval_token", token);
        }
        return frame;
    }

    private String readLine() throws IOException {
        var bytes = new java.io.ByteArrayOutputStream();
        for (int value; (value = in.readUnsignedByte()) != '\n'; ) {
            bytes.write(value);
        }
        return bytes.toString(StandardCharsets.UTF_8);
    }

    void write(String text) throws IOException {
        socket.getOutputStream().write(text.getBytes(StandardCharsets.UTF_8));
    }

    void send(Object body) throws IOException {
        String text = Json.write(body);
        write(Digests.proof(secret, "guest", sent++, challenge, text) + " " + text + "\n");
    }

    void request(Map<String, Object> frame, Integer uploadBytes) throws IOException {
        Map<String, Object> envelope = new HashMap<>();
        envelope.put("frame", frame);
        envelope.put("upload_bytes", uploadBytes);
        send(envelope);
    }

    /** Reads the next message of the host. */
    Map<?, ?> message() throws IOException {
        line = readLine();
        String body = line.substring(65);
        if (!line.equals(Digests.proof(secret, "host", received++, challenge, body) + " " + body)) {
            throw new AssertionError("the host does not prove the secret");
        }
        return (Map<?, ?>) Json.parse(body);
    }

    /** Reads to the reply. Sends {@code upload} when the host asks for it. */
    Map<?, ?> reply(byte[] upload) throws IOException {
        while (true) {
            Map<?, ?> message = message();
            if (message.get("download") instanceof Map<?, ?> download) {
                byte[] bytes = new byte[((Long) download.get("size_bytes")).intValue()];
                int filled = 0;
                for (int length; filled < bytes.length && (length = in.readInt()) > 0; ) {
                    in.readFully(bytes, filled, length);
                    filled += length;
                }
                file = filled == bytes.length ? bytes : null;
            } else if (message.containsKey("upload")) {
                socket.getOutputStream().write(upload);
                send(Map.of("sha256", Digests.hex(Digests.sha256().digest(upload))));
            } else {
                return (Map<?, ?>) message.get("reply");
            }
        }
    }

    /** Whether the host closed the connection without a word. */
    boolean isClosed() {
        try {
            return in.read() < 0;
        } catch (IOException error) {
            return !(error instanceof java.net.SocketTimeoutException);
        }
    }

    @Override
    public void close() throws IOException {
        socket.close();
    }
}
