package com.shukelabs.leghost;

import static org.junit.Assert.assertEquals;

import com.shukelabs.leghost.bridge.Platform.Access;
import java.util.Set;
import org.junit.Test;

public class MediaAccessTest {
    private static Access access(int sdk, String... granted) {
        return MediaPermission.access(sdk,
                name -> Set.of(granted).contains(name.substring("android.permission.".length())));
    }

    @Test
    public void eachVersionHasItsOwnPermission() {
        assertEquals(Access.FULL, access(30, "READ_EXTERNAL_STORAGE"));
        assertEquals(Access.NONE, access(33, "READ_EXTERNAL_STORAGE"));
        assertEquals(Access.FULL, access(33, "READ_MEDIA_VIDEO"));
        assertEquals(Access.LIMITED, access(34, "READ_MEDIA_VISUAL_USER_SELECTED"));
        assertEquals(Access.FULL,
                access(36, "READ_MEDIA_VIDEO", "READ_MEDIA_VISUAL_USER_SELECTED"));
        assertEquals(Access.NONE, access(36));
        assertEquals(1, MediaPermission.names(32).length);
        assertEquals(2, MediaPermission.names(34).length);
    }
}
