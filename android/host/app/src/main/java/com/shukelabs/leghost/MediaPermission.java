package com.shukelabs.leghost;

import com.shukelabs.leghost.bridge.Platform.Access;
import java.util.function.Predicate;

/** Which permission reads the videos on each Android version. */
final class MediaPermission {
    private static final String STORAGE = "android.permission.READ_EXTERNAL_STORAGE";
    private static final String VIDEO = "android.permission.READ_MEDIA_VIDEO";
    private static final String SELECTED = "android.permission.READ_MEDIA_VISUAL_USER_SELECTED";

    private MediaPermission() {}

    /** The permissions the app asks for. */
    static String[] names(int sdk) {
        if (sdk >= 34) {
            return new String[] {VIDEO, SELECTED};
        }
        return new String[] {sdk == 33 ? VIDEO : STORAGE};
    }

    static Access access(int sdk, Predicate<String> isGranted) {
        if (isGranted.test(sdk >= 33 ? VIDEO : STORAGE)) {
            return Access.FULL;
        }
        return sdk >= 34 && isGranted.test(SELECTED) ? Access.LIMITED : Access.NONE;
    }
}
