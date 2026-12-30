package com.shukelabs.leghost.bridge;

import java.io.Closeable;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

/**
 * The loopback endpoint of the bridge.
 *
 * <p>A connection proves the pairing secret within five seconds and carries one request. One
 * request runs at a time.
 */
public final class Listener implements Closeable {
    private static final int MAX_CONNECTIONS = 8;
    private static final long GREETING_MS = 5_000;
    /** How long the host waits for the guest to close after the answer. */
    private static final long GOODBYE_MS = 2_000;
    /** The part of the deadline the host keeps for its answer. */
    private static final long ANSWER_MS = 500;

    /** Hears how a request ended. It gets no value of the request. */
    public interface Observer {
        void finished(String capability, String status, String reason);
    }

    private final byte[] secret;
    private final Capabilities capabilities;
    private final Observer observer;
    private final Ledger ledger = new Ledger();
    private final AtomicLong fileBytesSent = new AtomicLong();
    private final ServerSocket server;
    private final ExecutorService workers = Executors.newCachedThreadPool();
    private final ScheduledExecutorService clock = Executors.newSingleThreadScheduledExecutor();
    private final Semaphore turn = new Semaphore(1, true);
    private final Set<Wire> wires = new HashSet<>();
    private Operation running;
    private boolean closed;

    /** Binds the port of the pairing and starts to serve. */
    public Listener(Pairing pairing, Platform platform, Observer observer) throws IOException {
        secret = pairing.secret();
        capabilities = new Capabilities(platform);
        this.observer = observer;
        server = new ServerSocket();
        server.setReuseAddress(true);
        try {
            InetAddress loopback = InetAddress.getByAddress(new byte[] {127, 0, 0, 1});
            server.bind(new InetSocketAddress(loopback, pairing.port()), MAX_CONNECTIONS);
        } catch (IOException error) {
            server.close();
            throw error;
        }
        workers.execute(this::accept);
    }

    /** How many bytes of files the guest got since the start. */
    public long fileBytesSent() {
        return fileBytesSent.get();
    }

    int port() {
        return server.getLocalPort();
    }

    /** Stops the endpoint. A request that runs is cancelled and still gets its answer. */
    @Override
    public void close() {
        Operation operation;
        synchronized (this) {
            closed = true;
            operation = running;
            if (operation == null) {
                wires.forEach(Wire::close);
            }
        }
        try {
            server.close();
        } catch (IOException ignored) {
            // The port is closed either way.
        }
        if (operation != null) {
            operation.stop(Failure.cancelled());
        }
        workers.shutdown();
        clock.shutdown();
    }

    private void accept() {
        while (true) {
            try {
                Socket socket = server.accept();
                Wire wire = new Wire(socket, secret);
                synchronized (this) {
                    if (closed || wires.size() >= MAX_CONNECTIONS) {
                        wire.close();
                        continue;
                    }
                    wires.add(wire);
                    workers.execute(() -> serve(wire));
                }
            } catch (IOException error) {
                if (server.isClosed()) {
                    return;
                }
            }
        }
    }

    private void serve(Wire wire) {
        try (wire) {
            var greeting = clock.schedule(wire::close, GREETING_MS, TimeUnit.MILLISECONDS);
            wire.greet();
            String line = wire.receive();
            long arrived = System.nanoTime();
            greeting.cancel(false);
            Map<String, Object> answer = answer(wire, Json.parse(line), arrived);
            if (answer != null) {
                wire.send(Map.of("reply", answer));
                wire.finish(GOODBYE_MS);
            }
        } catch (IOException | RuntimeException error) {
            // The guest went away, or what it sent is not a request: there is no answer.
        } finally {
            synchronized (this) {
                wires.remove(wire);
            }
        }
    }

    /** The answer to a request, or null when the frame names no request. */
    private Map<String, Object> answer(Wire wire, Object envelope, long arrived) {
        if (!(envelope instanceof Map<?, ?> members)
                || !members.keySet().equals(Set.of("frame", "upload_bytes"))
                || !(members.get("frame") instanceof Map<?, ?> frame)
                || !HostRequest.isIdentified(frame)) {
            return null;
        }
        Map<String, Object> answer = new LinkedHashMap<>();
        answer.put("version", 1);
        answer.put("nonce", frame.get("nonce"));
        answer.put("request_id", frame.get("request_id"));
        answer.put("result", null);
        answer.put("error", null);
        String capability = "";
        String reason = "";
        try {
            HostRequest request = HostRequest.read(frame);
            if (!Capabilities.serves(request.capability())) {
                throw Failure.unavailable("capability_unsupported",
                        "the Android host does not serve this capability");
            }
            capability = request.capability();
            String digest = HostRequest.checkDigest(frame);
            run(wire, request, digest, members.get("upload_bytes"), arrived, answer);
        } catch (Failure failure) {
            reason = failure.reason;
            answer.put("status", failure.status);
            answer.put("error", Map.of("reason", reason, "message", failure.getMessage()));
        }
        observer.finished(capability, (String) answer.get("status"), reason);
        return answer;
    }

    private void run(Wire wire, HostRequest request, String digest, Object uploadBytes,
            long arrived, Map<String, Object> answer) throws Failure {
        long patience = TimeUnit.MILLISECONDS.toNanos(request.timeoutMs());
        long reserve = Math.min(TimeUnit.MILLISECONDS.toNanos(ANSWER_MS), patience / 2);
        long deadline = arrived + patience - reserve;
        Operation operation = new Operation(wire, deadline, fileBytesSent);
        // The first timer ends what waits for the user or for a provider. The second one ends a
        // write to a guest that does not read.
        var stop = clock.schedule(() -> operation.stop(Failure.timeout()),
                deadline - System.nanoTime(), TimeUnit.NANOSECONDS);
        var hangUp = clock.schedule(wire::close, patience, TimeUnit.NANOSECONDS);
        try {
            takeTurn(operation);
            try {
                perform(request, digest, uploadBytes, operation, answer);
            } finally {
                synchronized (this) {
                    running = null;
                }
                turn.release();
            }
        } finally {
            stop.cancel(false);
            hangUp.cancel(false);
        }
    }

    private void takeTurn(Operation operation) throws Failure {
        try {
            while (!turn.tryAcquire(50, TimeUnit.MILLISECONDS)) {
                operation.check();
            }
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            throw Failure.cancelled();
        }
        synchronized (this) {
            running = operation;
            if (closed) {
                operation.stop(Failure.cancelled());
            }
        }
    }

    private void perform(HostRequest request, String digest, Object uploadBytes,
            Operation operation, Map<String, Object> answer) throws Failure {
        String token = request.approvalToken();
        long now = TimeUnit.NANOSECONDS.toSeconds(System.nanoTime());
        if (token == null && Capabilities.needsApproval(request.capability())) {
            Map<String, Object> review = capabilities.preview(request, uploadBytes, operation);
            answer.put("result", Map.of("review", review,
                    "approval_token", ledger.issue(request.capability(), digest, now)));
            answer.put("status", "approval_required");
            return;
        }
        boolean decided = false;
        if (token != null) {
            ledger.begin(token, request.capability(), digest, now);
        }
        try {
            answer.put("result", capabilities.perform(request, uploadBytes, operation));
            answer.put("status", "ok");
            decided = true;
        } catch (Failure failure) {
            decided = failure.status.equals("denied");
            throw failure;
        } catch (RuntimeException error) {
            throw Failure.ioFailure("the host failed");
        } finally {
            if (token != null) {
                ledger.finish(token, decided);
            }
        }
    }
}
