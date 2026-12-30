package com.shukelabs.leghost.bridge;

import java.util.Map;
import java.util.Set;

/** The version 1 frame of a request, checked field by field. */
record HostRequest(String requestId, String nonce, String capability, Map<?, ?> input,
        String approvalToken, long timeoutMs) {
    private static final Set<String> FIELDS = Set.of("version", "request_id", "nonce",
            "capability", "input", "input_sha256", "approval_token", "timeout_ms");

    /** Whether an answer can name the request. */
    static boolean isIdentified(Map<?, ?> frame) {
        return isText(frame.get("request_id"), 128) && isText(frame.get("nonce"), 128);
    }

    private static boolean isText(Object value, int maxBytes) {
        return value instanceof String text && Validation.isPrintable(text, maxBytes);
    }

    static HostRequest read(Map<?, ?> frame) throws Failure {
        if (!FIELDS.containsAll(frame.keySet())) {
            throw Failure.protocol("the request carries an unknown field");
        }
        if (!Long.valueOf(1).equals(frame.get("version"))) {
            throw Failure.protocol("the request does not speak version 1");
        }
        Object token = frame.get("approval_token");
        if (!isText(frame.get("capability"), 64) || !(frame.get("input") instanceof Map<?, ?> input)
                || (token != null && !isText(token, 256))) {
            throw Failure.protocol("a field of the request has another type");
        }
        if (!(frame.get("timeout_ms") instanceof Long timeout) || timeout < 100 || timeout > 30_000) {
            throw Failure.protocol("the request deadline is out of range");
        }
        return new HostRequest((String) frame.get("request_id"), (String) frame.get("nonce"),
                (String) frame.get("capability"), input, (String) token, timeout);
    }

    /** The digest of the input. It has to be the one the frame names. */
    static String checkDigest(Map<?, ?> frame) throws Failure {
        String digest;
        try {
            digest = Digests.sha256(Json.write(frame.get("input")));
        } catch (IllegalArgumentException error) {
            throw Failure.protocol("the input holds a number the host does not take");
        }
        if (!digest.equals(frame.get("input_sha256"))) {
            throw Failure.protocol("the input digest does not match the input");
        }
        return digest;
    }
}
