package com.shukelabs.leghost.bridge;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import com.shukelabs.leghost.bridge.Platform.Access;
import com.shukelabs.leghost.bridge.Platform.Video;
import java.io.IOException;
import java.time.Instant;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.stream.Collectors;
import org.junit.After;
import org.junit.Before;
import org.junit.Test;

/** Every capability across a real loopback connection, on a {@link FakePlatform}. */
public class ListenerTest {
    private static final String SEARCH =
            "{\"filter\":{\"media_type\":\"video\"},\"sort\":\"duration_desc\"}";
    private static final String IMPORT = "{\"destination\":\"guest_workspace\"}";
    private static final String EXPORT = "{\"copy_id\":\"c1\",\"relative_path\":\"c1/notes.txt\","
            + "\"destination\":\"files_picker\"}";
    private static final byte[] NOTES = "some notes".getBytes();

    private final FakePlatform platform = new FakePlatform();
    private final byte[] secret = Digests.random(32);
    private final List<String> finished = new java.util.concurrent.CopyOnWriteArrayList<>();
    private Listener listener;
    private byte[] file;
    private String line;

    @Before
    public void start() throws IOException {
        listener = new Listener(new Pairing(0, secret), platform,
                (capability, status, reason) -> finished.add(capability + " " + status + " " + reason));
        platform.videos = List.of(video(1, "short.mp4", 1_000, "2026-01-01T00:00:00Z"),
                video(2, "long.mp4", 9_000, "2025-01-01T00:00:00.5Z"),
                video(3, "middle.mp4", 5_000, "2024-01-01T00:00:00Z"));
    }

    @After
    public void stop() {
        listener.close();
    }

    private static Video video(long id, String name, long duration, String created) {
        return new Video(id, name, duration, Instant.parse(created), 640, 480, 7);
    }

    private Map<?, ?> ask(String capability, String input, String token, long timeout) {
        try (Guest guest = new Guest(listener.port(), secret)) {
            guest.request(Guest.frame(capability, input, token, timeout),
                    capability.equals("files.export") ? NOTES.length : null);
            Map<?, ?> reply = guest.reply(NOTES);
            file = guest.file;
            line = guest.line;
            assertEquals("n-1", reply.get("nonce"));
            assertEquals("r-1", reply.get("request_id"));
            assertEquals(Set.of("version", "nonce", "request_id", "status", "result", "error"),
                    reply.keySet());
            for (String hidden : List.of("content:", "/data/", "/storage/", "file:")) {
                assertFalse(line, line.contains(hidden));
            }
            return reply;
        } catch (IOException error) {
            throw new AssertionError(error);
        }
    }

    private Map<?, ?> ask(String capability, String input) {
        return ask(capability, input, null, 5_000);
    }

    /** Runs the preview and then the request with its token. */
    private Map<?, ?> approve(String capability, String input, long timeout) {
        return ask(capability, input, token(capability, input), timeout);
    }

    private String token(String capability, String input) {
        Map<?, ?> preview = ask(capability, input);
        assertEquals(line, "approval_required", preview.get("status"));
        return (String) ((Map<?, ?>) preview.get("result")).get("approval_token");
    }

    private Map<?, ?> result(Map<?, ?> reply) {
        assertEquals(line, "ok", reply.get("status"));
        assertNull(reply.get("error"));
        return (Map<?, ?>) reply.get("result");
    }

    private void assertFailure(String status, String reason, Map<?, ?> reply) {
        assertEquals(line, status, reply.get("status"));
        assertEquals(line, reason, ((Map<?, ?>) reply.get("error")).get("reason"));
        assertNull(reply.get("result"));
    }

    private List<Map<?, ?>> assets(Map<?, ?> reply) {
        return ((List<?>) result(reply).get("assets")).stream()
                .map(asset -> (Map<?, ?>) asset).collect(Collectors.toList());
    }

    private String mediaExport() {
        Object id = assets(ask("media.search", SEARCH)).get(0).get("asset_id");
        return "{\"asset_id\":\"" + id + "\",\"destination\":\"guest_workspace\"}";
    }

    @Test
    public void theLongestVideoComesFirstAndNoVideoByteIsSent() {
        Map<?, ?> reply = ask("media.search", SEARCH);
        assertEquals("full", result(reply).get("authorization"));
        assertEquals(false, result(reply).get("truncated"));
        assertEquals(List.of(9_000L, 5_000L, 1_000L), assets(reply).stream()
                .map(asset -> asset.get("duration_ms")).collect(Collectors.toList()));
        Map<?, ?> longest = assets(reply).get(0);
        assertEquals(Set.of("asset_id", "media_type", "duration_ms", "created_at", "width", "height",
                "size_bytes"), longest.keySet());
        assertEquals("2025-01-01T00:00:00.500Z", longest.get("created_at"));
        assertEquals(0, listener.fileBytesSent());
        assertEquals(List.of("videos"), platform.calls);
        assertEquals(longest, assets(ask("media.search", SEARCH)).get(0));
    }

    @Test
    public void aSearchFiltersSortsAndTruncates() {
        String input = "{\"filter\":{\"media_type\":\"video\",\"created_after\":\"2025-01-01T00:00:00Z\","
                + "\"created_before\":\"2026-01-01T08:00:00+08:00\"},\"sort\":\"created_desc\",\"limit\":1}";
        Map<?, ?> reply = ask("media.search", input);
        assertEquals(1, assets(reply).size());
        assertEquals(1_000L, assets(reply).get(0).get("duration_ms"));
        assertEquals(true, result(reply).get("truncated"));
        assertEquals(2, assets(ask("media.search", input.replace("\"limit\":1", "\"limit\":2"))).size());
    }

    @Test
    public void aVideoWithoutUsableMetadataIsLeftOut() {
        List<Video> videos = new ArrayList<>(platform.videos);
        videos.add(new Video(4, "a", -1, Instant.EPOCH, 1, 1, 1));
        videos.add(new Video(5, "a", 1, Instant.EPOCH, 0, 1, 1));
        videos.add(new Video(6, "a", 1, Instant.EPOCH, 1, 1, -1));
        videos.add(new Video(7, "a", 1, Instant.EPOCH.minusSeconds(1), 1, 1, 1));
        // A video over the transfer limit is still an answer to a search.
        videos.add(new Video(8, "a", 1, Instant.EPOCH, 1, 1, Validation.MAX_TRANSFER_BYTES * 20));
        platform.videos = videos;
        assertEquals(4, assets(ask("media.search", SEARCH)).size());
    }

    @Test
    public void equalVideosAreInTheOrderOfTheirIds() {
        List<Video> videos = new ArrayList<>();
        for (int id = 0; id < 50; id++) {
            videos.add(video(id, "same.mp4", 1_000, "2026-01-01T00:00:00Z"));
        }
        platform.videos = videos;
        List<Object> ids = assets(ask("media.search", SEARCH)).stream().map(asset -> asset.get("asset_id"))
                .collect(Collectors.toList());
        assertEquals(20, ids.size());
        assertEquals(ids.stream().sorted().collect(Collectors.toList()), ids);
    }

    @Test
    public void anApprovedVideoReachesTheGuestWhole() {
        platform.content = new byte[300_001];
        platform.content[300_000] = 1;
        String input = mediaExport();
        Map<?, ?> preview = ask("media.export", input);
        Map<?, ?> review = (Map<?, ?>) ((Map<?, ?>) preview.get("result")).get("review");
        assertEquals("long.mp4", review.get("file"));
        assertEquals(List.of("videos"), platform.calls);
        String token = (String) ((Map<?, ?>) preview.get("result")).get("approval_token");
        Map<?, ?> result = result(ask("media.export", input, token, 5_000));
        assertArrayEquals(platform.content, file);
        assertEquals(Set.of("authorization", "copy_id", "relative_path", "name", "media_type",
                "size_bytes", "sha256"), result.keySet());
        assertEquals(result.get("copy_id") + "/long.mp4", result.get("relative_path"));
        assertEquals(Digests.hex(Digests.sha256().digest(platform.content)), result.get("sha256"));
        assertEquals(300_001, listener.fileBytesSent());
        assertFailure("denied", "approval_used", ask("media.export", input, token, 5_000));
        assertEquals("the screen is closed", "closed", platform.calls.get(platform.calls.size() - 1));
    }

    @Test
    public void aTokenAloneMovesNoFile() {
        String input = mediaExport();
        platform.confirm = operation -> {
            throw Failure.denied("user_refused", "no");
        };
        assertFailure("denied", "user_refused", approve("media.export", input, 5_000));
        assertFailure("denied", "user_refused", approve("files.export", EXPORT, 5_000));
        platform.confirm = operation -> {
            throw Failure.cancelled();
        };
        assertFailure("cancelled", "cancelled", approve("media.export", input, 5_000));
        assertFailure("cancelled", "cancelled", approve("files.export", EXPORT, 5_000));
        assertNull(file);
        assertTrue(platform.folder.isEmpty());
        assertFalse(platform.calls.contains("open") || platform.calls.contains("create"));
    }

    @Test
    public void anIdTheHostDidNotGiveIsNotFound() {
        String input = mediaExport();
        for (String id : List.of("0".repeat(32), "2", "content://media/external/video/media/2")) {
            assertFailure("error", "asset_not_found", ask("media.export",
                    "{\"asset_id\":\"" + id + "\",\"destination\":\"guest_workspace\"}"));
        }
        platform.videos = List.of();
        assertFailure("error", "asset_not_found", ask("media.export", input));
    }

    @Test
    public void aFileOverTheLimitIsRefusedBeforeItMoves() {
        platform.videos = List.of(new Video(1, "a.mp4", 1, Instant.EPOCH, 1, 1,
                Validation.MAX_TRANSFER_BYTES + 1));
        assertFailure("error", "size_limit", ask("media.export", mediaExport()));
    }

    @Test
    public void aVideoThatEndsEarlyIsDroppedWithTheReason() {
        String input = mediaExport();
        platform.content = new byte[1_000];
        platform.stream = new java.io.ByteArrayInputStream(new byte[400]);
        assertFailure("error", "io_failure", approve("media.export", input, 5_000));
        assertNull(file);

        // The deadline comes while the video is on its way.
        platform.stream = new java.io.InputStream() {
            @Override
            public int read() {
                return 0;
            }

            @Override
            public int read(byte[] bytes, int start, int length) throws IOException {
                java.util.concurrent.locks.LockSupport.parkNanos(20_000_000);
                return 1;
            }
        };
        assertFailure("error", "timeout", approve("media.export", input, 1_000));
        assertNull(file);
    }

    /** The guest is still sending when the host answers. */
    @Test
    public void anAnswerBeforeTheEndOfAnUploadIsNotLost() throws IOException {
        String token = token("files.export", EXPORT);
        platform.stagingFails = true;
        byte[] large = new byte[32 << 20];
        try (Guest guest = new Guest(listener.port(), secret)) {
            guest.request(Guest.frame("files.export", EXPORT, token, 5_000), large.length);
            Map<?, ?> reply = guest.reply(large);
            line = guest.line;
            assertFailure("error", "insufficient_space", reply);
        }
    }

    @Test
    public void aPickedFileReachesTheGuest() {
        for (boolean piped : new boolean[] {false, true}) {
            platform.piped = piped;
            platform.content = NOTES;
            Map<?, ?> result = result(ask("files.import", IMPORT));
            assertArrayEquals(NOTES, file);
            assertEquals(Set.of("copy_id", "relative_path", "name", "content_type", "size_bytes",
                    "sha256"), result.keySet());
            assertEquals("text/plain", result.get("content_type"));
        }
    }

    @Test
    public void aPickedFileWithoutASafeNameIsRefused() {
        platform.pickedName = "../notes.txt";
        assertFailure("denied", "invalid_selection", ask("files.import", IMPORT));
        platform.pickedName = null;
        assertFailure("denied", "invalid_selection", ask("files.import", IMPORT));
        assertNull(file);
    }

    @Test
    public void aFileOfTheGuestReachesThePickedFolder() {
        Map<?, ?> result = result(approve("files.export", EXPORT, 5_000));
        assertEquals(Set.of("export_id", "name", "content_type", "size_bytes", "sha256"),
                result.keySet());
        assertEquals(Set.of("notes.txt"), platform.folder.keySet());
        assertArrayEquals(NOTES, platform.folder.get("notes.txt"));

        assertFailure("denied", "duplicate_destination", approve("files.export", EXPORT, 5_000));
        assertEquals(Set.of("notes.txt"), platform.folder.keySet());
    }

    @Test
    public void theReviewOfAnExportNamesThePickedFolder() {
        platform.confirm = operation -> assertTrue(platform.folder.isEmpty());
        String token = token("files.export", EXPORT);
        assertFalse("the guest does not learn the folder", line.contains("picked"));
        result(ask("files.export", EXPORT, token, 5_000));
        assertFalse("the guest does not learn the folder", line.contains("picked"));
        assertEquals(List.of("screen", "pick folder", "confirm " + new Platform.Review(
                "Copy a file out of the guest", "notes.txt", NOTES.length, "Movies/picked"),
                "create", "closed"), platform.calls);

        platform.calls.clear();
        assertFailure("denied", "duplicate_destination", approve("files.export", EXPORT, 5_000));
        assertEquals("nothing to allow", List.of("screen", "pick folder", "closed"),
                platform.calls);
    }

    @Test
    public void anUnsupportedFolderGetsNoFile() {
        platform.folderSupported = false;
        assertFailure("denied", "invalid_selection", approve("files.export", EXPORT, 5_000));
        assertEquals(List.of("screen", "pick folder", "closed"), platform.calls);
    }

    @Test
    public void aFailedWriteLeavesNoPart() {
        platform.writeFails = true;
        assertFailure("error", "insufficient_space", approve("files.export", EXPORT, 5_000));
        assertTrue(platform.folder.isEmpty());

        platform.deleteFails = true;
        assertFailure("error", "io_failure", approve("files.export", EXPORT, 5_000));
        assertTrue(line, line.contains("is left in the folder"));
        assertTrue(platform.folder.keySet().stream().allMatch(name -> name.endsWith(".part")));
    }

    @Test
    public void aNameSharedStorageWouldChangeIsRefused() {
        assertFailure("denied", "invalid_selection",
                ask("files.export", EXPORT.replace("notes.txt", "what?.txt")));
    }

    @Test
    public void aRequestWithoutAScreenIsAnsweredAtOnce() {
        String input = mediaExport();
        String token = token("media.export", input);
        platform.screenAvailable = false;
        assertFailure("unavailable", "picker_unavailable", ask("media.export", input));
        assertFailure("unavailable", "picker_unavailable", ask("media.export", input, token, 5_000));
        assertFailure("unavailable", "picker_unavailable", ask("files.export", EXPORT));
        assertFailure("unavailable", "picker_unavailable", ask("files.import", IMPORT));
        result(ask("media.search", SEARCH));
        platform.access = Access.NONE;
        assertFailure("unavailable", "picker_unavailable", ask("media.search", SEARCH));
    }

    @Test
    public void aRequestTheUserIgnoresTimesOut() {
        String input = mediaExport();
        String token = token("media.export", input);
        platform.confirm = FakePlatform::ignore;
        assertFailure("error", "timeout", ask("media.export", input, token, 1_000));
        assertFailure("denied", "approval_unknown", ask("media.export", input, token, 1_000));
        assertTrue(platform.calls.contains("closed"));
    }

    @Test
    public void aGuestThatLeavesEndsTheRequest() throws Exception {
        CompletableFuture<Void> shown = new CompletableFuture<>();
        CompletableFuture<Failure> ended = new CompletableFuture<>();
        String token = token("files.export", EXPORT);
        platform.confirm = operation -> {
            shown.complete(null);
            try {
                FakePlatform.ignore(operation);
            } catch (Failure failure) {
                ended.complete(failure);
                throw failure;
            }
        };
        try (Guest guest = new Guest(listener.port(), secret)) {
            guest.request(Guest.frame("files.export", EXPORT, token, 30_000), NOTES.length);
            shown.get();
        }
        assertEquals("cancelled", ended.get().status);
        platform.confirm = operation -> {};
        result(approve("files.export", EXPORT, 5_000));
        assertEquals("the next request runs", Set.of("notes.txt"), platform.folder.keySet());
    }

    @Test
    public void aStoppedHostCancelsTheRequest() throws Exception {
        String token = token("files.export", EXPORT);
        platform.confirm = operation -> {
            new Thread(listener::close).start();
            FakePlatform.ignore(operation);
        };
        assertFailure("cancelled", "cancelled", ask("files.export", EXPORT, token, 30_000));
    }

    @Test
    public void onlyTheFourNamesReachThePlatform() {
        for (String name : List.of("photos.search", "photos.list", "files.list", "shortcuts.invoke",
                "media.delete", "android.intent.action.VIEW")) {
            assertFailure("unavailable", "capability_unsupported", ask(name, "{\"n\":1}"));
        }
        assertEquals(List.of(), platform.calls);
        assertEquals(" unavailable capability_unsupported", finished.get(0));
    }

    /** The platform takes no text of a request but the file name on the review. */
    @Test
    public void noInputBecomesAnActionOrAUri() {
        String evil = "content://com.example/1#Intent;action=android.intent.action.VIEW;end";
        for (String input : List.of(
                "{\"destination\":\"" + evil + "\"}",
                "{\"destination\":\"guest_workspace\",\"uri\":\"" + evil + "\"}")) {
            assertFailure("error", "invalid_input", ask("files.import", input));
        }
        assertFailure("error", "invalid_input", ask("files.export",
                EXPORT.replace("}", ",\"filename\":\"" + evil + "\"}")));
        assertFailure("error", "invalid_input", ask("files.export",
                EXPORT.replace("c1/notes.txt", evil)));
        assertFailure("error", "invalid_input", ask("media.search",
                SEARCH.replace("\"video\"", "\"" + evil + "\"")));
        assertEquals(List.of(), platform.calls);
    }

    @Test
    public void aGuestWithoutTheSecretGetsNoAnswer() throws IOException {
        try (Guest guest = new Guest(listener.port(), Digests.random(32))) {
            guest.request(Guest.frame("media.search", SEARCH, null, 5_000), null);
            assertTrue(guest.isClosed());
        }
        try (Guest guest = new Guest(listener.port(), secret)) {
            guest.write("GET / HTTP/1.1\n");
            assertTrue(guest.isClosed());
        }
        try (Guest guest = new Guest(listener.port(), secret)) {
            guest.write("a".repeat(70_000));
            assertTrue(guest.isClosed());
        }
        assertEquals(List.of(), platform.calls);
        assertEquals(List.of(), finished);
    }

    @Test
    public void aFrameOutsideTheProtocolReachesNoCapability() throws IOException {
        Map<String, Object> changes = new java.util.HashMap<>();
        changes.put("version", 2);
        changes.put("timeout_ms", 99);
        changes.put("input_sha256", "0".repeat(64));
        changes.put("path", "/data");
        changes.put("input", List.of());
        changes.put("approval_token", 5);
        for (Map.Entry<String, Object> change : changes.entrySet()) {
            Map<String, Object> frame = Guest.frame("media.search", SEARCH, null, 5_000);
            frame.put(change.getKey(), change.getValue());
            try (Guest guest = new Guest(listener.port(), secret)) {
                guest.request(frame, null);
                Map<?, ?> reply = guest.reply(null);
                line = guest.line;
                assertFailure("error", "host_protocol_violation", reply);
            }
        }
        assertEquals(List.of(), platform.calls);
    }
}
