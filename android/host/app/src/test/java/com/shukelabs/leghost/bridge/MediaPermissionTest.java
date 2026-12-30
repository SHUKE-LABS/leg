package com.shukelabs.leghost.bridge;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertThrows;

import com.shukelabs.leghost.bridge.Platform.Access;
import com.shukelabs.leghost.bridge.Platform.Decision;
import java.util.Map;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.Test;

/** What {@code media.search} answers in every state of the permission. */
public class MediaPermissionTest {
    private final FakePlatform platform = new FakePlatform();

    private Map<String, Object> search() throws Failure {
        Map<?, ?> input = (Map<?, ?>) Json.parse(
                "{\"filter\":{\"media_type\":\"video\"},\"sort\":\"duration_desc\"}");
        // The deadline is far away and the guest is not looked at, so there is no connection.
        Operation operation = new Operation(null, System.nanoTime() + 60_000_000_000L, new AtomicLong());
        return new Capabilities(platform).perform(
                new HostRequest("r-1", "n-1", "media.search", input, null, 5_000), null, operation);
    }

    private void assertFailure(String status, String reason) {
        Failure failure = assertThrows(Failure.class, this::search);
        assertEquals(status, failure.status);
        assertEquals(reason, failure.reason);
    }

    @Test
    public void noDecisionIsAuthorizationFailed() {
        platform.access = Access.NONE;
        platform.decision = Decision.NONE;
        assertFailure("unavailable", "authorization_failed");

        platform.access = Access.FULL;
        platform.videos = null;
        assertFailure("unavailable", "authorization_failed");
    }

    @Test
    public void aRefusedPermissionIsDenied() {
        platform.access = Access.NONE;
        assertFailure("denied", "user_refused");
    }

    @Test
    public void aGrantedPermissionSaysHowFarItGoes() throws Failure {
        for (Access access : new Access[] {Access.LIMITED, Access.FULL}) {
            platform.access = Access.NONE;
            platform.accessAfterRequest = access;
            assertEquals(access.name().toLowerCase(java.util.Locale.ROOT),
                    search().get("authorization"));
        }
    }

    @Test
    public void aPermissionThatGoesAwayIsRevoked() {
        platform.onVideos = () -> platform.access = Access.NONE;
        assertFailure("unavailable", "permission_revoked");
    }
}
