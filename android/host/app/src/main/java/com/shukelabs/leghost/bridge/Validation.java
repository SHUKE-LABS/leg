package com.shukelabs.leghost.bridge;

import java.nio.charset.StandardCharsets;
import java.text.Normalizer;
import java.time.DateTimeException;
import java.time.Instant;
import java.time.LocalDateTime;
import java.time.ZoneOffset;
import java.util.Locale;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** The rules for values, the same as in {@code src/bridge/schema.rs}. */
public final class Validation {
    /** The largest file that crosses the bridge. */
    public static final long MAX_TRANSFER_BYTES = 256L * 1024 * 1024;

    private static final Pattern GENERATED_ID = Pattern.compile("[a-z0-9][a-z0-9-]{0,63}");
    private static final Pattern CONTENT_TYPE =
            Pattern.compile("[a-z0-9][a-z0-9!#$&\\-^_.+]*/[a-z0-9][a-z0-9!#$&\\-^_.+]*");
    private static final Pattern DATE = Pattern.compile(
            "([0-9]{4}(?:-[0-9]{2}){2}T[0-9]{2}(?::[0-9]{2}){2}(?:\\.[0-9]{1,9})?)"
                    + "(?:Z|([+-])([01][0-9]|2[0-3]):([0-5][0-9]))");

    private Validation() {}

    private static int bytes(String text) {
        return text.getBytes(StandardCharsets.UTF_8).length;
    }

    static boolean isPrintable(String text, int maxBytes) {
        return !text.isEmpty() && bytes(text) <= maxBytes
                && text.chars().noneMatch(Character::isISOControl);
    }

    static boolean isGeneratedId(String text) {
        return GENERATED_ID.matcher(text).matches();
    }

    /** Whether a file name is written as is. A name that would need a change is refused. */
    static boolean isSafeName(String name) {
        return isPrintable(name, 128)
                && name.chars().noneMatch(c -> c == '/' || c == '\\' || c == ':')
                && " .".indexOf(name.charAt(0)) < 0
                && " .".indexOf(name.charAt(name.length() - 1)) < 0
                && !Json.hasLoneSurrogate(name)
                && Normalizer.isNormalized(name, Normalizer.Form.NFC);
    }

    /** Whether shared storage takes the safe name without a change. */
    static boolean isSharedStorageName(String name) {
        return name.chars().noneMatch(c -> "\"*<>?|".indexOf(c) >= 0);
    }

    /** The name in {@code copy_id/name}, or null. */
    static String managedName(String path, String copyId) {
        if (bytes(path) > 256 || !path.startsWith(copyId + "/")) {
            return null;
        }
        String name = path.substring(copyId.length() + 1);
        return isSafeName(name) ? name : null;
    }

    /** The {@code type/subtype} of a content type that a provider or a table named. */
    static String contentType(String raw) {
        String type = raw == null ? "" : raw.split(";")[0].trim().toLowerCase(Locale.ROOT);
        return type.length() <= 128 && CONTENT_TYPE.matcher(type).matches()
                ? type : "application/octet-stream";
    }

    /** Reads an RFC 3339 date-time, or returns null. */
    static Instant date(String text) {
        Matcher date = DATE.matcher(text.toUpperCase(Locale.ROOT));
        if (!date.matches()) {
            return null;
        }
        // An offset here may be up to 23:59; the one of java.time ends at 18:00.
        long offset = date.group(2) == null ? 0 : Integer.parseInt(date.group(2) + "1")
                * (Integer.parseInt(date.group(3)) * 3600L + Integer.parseInt(date.group(4)) * 60L);
        try {
            return LocalDateTime.parse(date.group(1)).toInstant(ZoneOffset.UTC).minusSeconds(offset);
        } catch (DateTimeException error) {
            return null;
        }
    }
}
