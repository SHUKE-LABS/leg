package com.shukelabs.leghost.bridge;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertThrows;

import org.junit.Test;

public class LedgerTest {
    private final Ledger ledger = new Ledger();

    private void assertRefused(String reason, String token, String capability, String input, long now) {
        Failure failure =
                assertThrows(Failure.class, () -> ledger.begin(token, capability, input, now));
        assertEquals("denied", failure.status);
        assertEquals(reason, failure.reason);
    }

    @Test
    public void aTokenIsGoodOnceForOneRequest() throws Failure {
        String token = ledger.issue("media.export", "input", 0);
        assertRefused("approval_unknown", "another-token-0000", "media.export", "input", 1);
        assertRefused("approval_mismatch", token, "files.export", "input", 1);
        assertRefused("approval_mismatch", token, "media.export", "other", 1);
        assertRefused("approval_expired", token, "media.export", "input", 601);
        ledger.begin(token, "media.export", "input", 600);
        assertRefused("approval_used", token, "media.export", "input", 600);
        ledger.finish(token, true);
        assertRefused("approval_used", token, "media.export", "input", 600);
    }

    @Test
    public void aRequestWithoutADecisionInvalidatesItsToken() throws Failure {
        String token = ledger.issue("media.export", "input", 0);
        ledger.begin(token, "media.export", "input", 1);
        ledger.finish(token, false);
        assertRefused("approval_unknown", token, "media.export", "input", 1);
    }

    @Test
    public void theOldestApprovalMakesRoom() throws Failure {
        String first = ledger.issue("media.export", "input", 0);
        String second = ledger.issue("media.export", "input", 0);
        for (int count = 0; count < 31; count++) {
            ledger.issue("media.export", "input", 0);
        }
        assertRefused("approval_unknown", first, "media.export", "input", 1);
        ledger.begin(second, "media.export", "input", 1);
    }
}
