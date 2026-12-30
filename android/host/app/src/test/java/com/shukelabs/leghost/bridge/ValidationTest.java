package com.shukelabs.leghost.bridge;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import java.time.Instant;
import java.util.List;
import org.junit.Test;

public class ValidationTest {
    @Test
    public void aFileNameIsTakenAsIsOrRefused() {
        for (String name : List.of("clip.mp4", "é 視頻.mp4", "a".repeat(128))) {
            assertTrue(name, Validation.isSafeName(name));
        }
        for (String name : List.of("", ".", "..", ".a", "a.", " a", "a ", "a/b", "a\\b", "content:a",
                "a\u0000", "a\u0085", "e\u0301", "\uD800", "a".repeat(129), "é".repeat(65))) {
            assertFalse(name, Validation.isSafeName(name));
        }
        assertFalse(Validation.isSharedStorageName("what?.mp4"));
    }

    @Test
    public void aManagedPathIsTheCopyAndItsName() {
        assertEquals("a.txt", Validation.managedName("c1/a.txt", "c1"));
        for (String path : List.of("c2/a.txt", "c1/../a.txt", "c1/", "c1", "/c1/a.txt", "c1/b/a.txt")) {
            assertNull(path, Validation.managedName(path, "c1"));
        }
    }

    @Test
    public void aDateIsAStrictInstant() {
        assertEquals(Instant.ofEpochSecond(1_709_179_200, 500_000_000),
                Validation.date("2024-02-29T12:00:00.5+08:00"));
        assertEquals(Instant.ofEpochSecond(1_709_179_200), Validation.date("2024-02-29t04:00:00z"));
        assertEquals(Instant.parse("2023-12-31T00:01:00Z"), Validation.date("2024-01-01T00:00:00+23:59"));
        for (String text : List.of("2023-02-29T12:00:00Z", "2024-01-01T24:00:00Z", "2024-01-01T00:00:60Z",
                "2024-01-01 00:00:00Z", "2024-01-01T00:00:00", "2024-01-01T00:00:00.1234567890Z",
                "2024-01-01T00:00:00+24:00", "2024-01-01T00:00:00+0800", "٢٠٢٤-01-01T00:00:00Z")) {
            assertNull(text, Validation.date(text));
        }
    }

    @Test
    public void aContentTypeIsNormalizedOrUnknown() {
        assertEquals("text/plain", Validation.contentType("Text/Plain; charset=utf-8"));
        for (String type : new String[] {null, "", "video", "*/*", "a/b/c"}) {
            assertEquals("application/octet-stream", Validation.contentType(type));
        }
    }
}
