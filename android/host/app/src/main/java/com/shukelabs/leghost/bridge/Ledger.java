package com.shukelabs.leghost.bridge;

import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.Map;

/**
 * The approvals of this host, in memory.
 *
 * <p>It holds the digest of a token, never the token. A token is good for 600 seconds, for one
 * capability with one input, and once.
 */
final class Ledger {
    private static final int MAX_RECORDS = 32;
    private static final long LIFETIME_SECONDS = 600;

    private enum State { UNUSED, IN_FLIGHT, REDEEMED }

    private static final class Approval {
        final String capability;
        final String inputDigest;
        final long issuedAt;
        State state = State.UNUSED;

        Approval(String capability, String inputDigest, long issuedAt) {
            this.capability = capability;
            this.inputDigest = inputDigest;
            this.issuedAt = issuedAt;
        }

        boolean isExpired(long now) {
            return now > issuedAt + LIFETIME_SECONDS;
        }
    }

    private final Map<String, Approval> approvals = new LinkedHashMap<>();

    /** Records a preview and returns its token. */
    synchronized String issue(String capability, String inputDigest, long now) {
        approvals.values().removeIf(approval -> approval.isExpired(now));
        Iterator<String> oldest = approvals.keySet().iterator();
        while (approvals.size() >= MAX_RECORDS) {
            oldest.next();
            oldest.remove();
        }
        String token = Digests.randomId();
        approvals.put(Digests.sha256(token), new Approval(capability, inputDigest, now));
        return token;
    }

    /** Takes the token into use. */
    synchronized void begin(String token, String capability, String inputDigest, long now)
            throws Failure {
        Approval approval = approvals.get(Digests.sha256(token));
        if (approval == null) {
            throw Failure.denied("approval_unknown", "the host did not issue this approval");
        }
        if (approval.isExpired(now)) {
            throw Failure.denied("approval_expired", "the approval is older than 600 seconds");
        }
        if (approval.state != State.UNUSED) {
            throw Failure.denied("approval_used", "the approval was used before");
        }
        if (!approval.capability.equals(capability) || !approval.inputDigest.equals(inputDigest)) {
            throw Failure.denied("approval_mismatch", "the approval is for another request");
        }
        approval.state = State.IN_FLIGHT;
    }

    /** Ends the use of the token. A request without a decision invalidates it. */
    synchronized void finish(String token, boolean decided) {
        String key = Digests.sha256(token);
        Approval approval = approvals.get(key);
        if (approval != null && decided) {
            approval.state = State.REDEEMED;
        } else {
            approvals.remove(key);
        }
    }
}
