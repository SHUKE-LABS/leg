package com.shukelabs.leghost.bridge;

/** A request that ends without a result: a status, a stable reason, and a message. */
public final class Failure extends Exception {
    private static final long serialVersionUID = 1L;

    public final String status;
    public final String reason;

    private Failure(String status, String reason, String message) {
        super(message, null, false, false);
        this.status = status;
        this.reason = reason;
    }

    public static Failure denied(String reason, String message) {
        return new Failure("denied", reason, message);
    }

    public static Failure unavailable(String reason, String message) {
        return new Failure("unavailable", reason, message);
    }

    public static Failure error(String reason, String message) {
        return new Failure("error", reason, message);
    }

    public static Failure cancelled() {
        return new Failure("cancelled", "cancelled", "the request was cancelled");
    }

    public static Failure timeout() {
        return error("timeout", "the request ran past its deadline");
    }

    public static Failure ioFailure(String message) {
        return error("io_failure", message);
    }

    static Failure protocol(String message) {
        return error("host_protocol_violation", message);
    }
}
