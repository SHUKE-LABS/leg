package com.shukelabs.leghost.bridge;

import com.shukelabs.leghost.bridge.Platform.Access;
import com.shukelabs.leghost.bridge.Platform.Decision;
import com.shukelabs.leghost.bridge.Platform.Document;
import com.shukelabs.leghost.bridge.Platform.Folder;
import com.shukelabs.leghost.bridge.Platform.NewDocument;
import com.shukelabs.leghost.bridge.Platform.Review;
import com.shukelabs.leghost.bridge.Platform.Screen;
import com.shukelabs.leghost.bridge.Platform.Source;
import com.shukelabs.leghost.bridge.Platform.Staging;
import com.shukelabs.leghost.bridge.Platform.Video;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.time.Instant;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

/** The four capabilities of this host. */
final class Capabilities {
    private static final Set<String> NAMES =
            Set.of("media.search", "media.export", "files.import", "files.export");
    private static final long MAX_DURATION_MS = 604_800_000;
    private static final long MAX_DIMENSION = 32_768;
    private static final Instant YEAR_10000 = Instant.parse("9999-12-31T23:59:59Z").plusSeconds(1);

    private final Platform platform;
    /** The asset ids of this process, by the id the library has for the video. */
    private final Map<Long, String> assetIds = new HashMap<>();
    private final Map<String, Long> videoIds = new HashMap<>();

    Capabilities(Platform platform) {
        this.platform = platform;
    }

    static boolean serves(String name) {
        return NAMES.contains(name);
    }

    /** Whether a request without a token is a preview. */
    static boolean needsApproval(String name) {
        return name.endsWith(".export");
    }

    /** The one screen of a request, opened when it is first needed. */
    private final class Screens implements AutoCloseable {
        private final Operation operation;
        private Screen screen;

        Screens(Operation operation) {
            this.operation = operation;
        }

        Screen open() throws Failure {
            if (screen == null) {
                screen = platform.openScreen(operation);
            }
            return screen;
        }

        @Override
        public void close() {
            if (screen != null) {
                screen.close();
            }
        }
    }

    /** Says what an export would do. Nothing is done. */
    Map<String, Object> preview(HostRequest request, Object uploadBytes, Operation operation)
            throws Failure {
        Review review;
        if (request.capability().equals("media.export")) {
            try (Screens screens = new Screens(operation)) {
                review = MediaExport.read(request.input())
                        .review(video(request, screens, operation));
            }
        } else {
            review = FileExport.read(request.input(), uploadBytes)
                    .review("a folder that the user picks");
        }
        platform.checkScreen();
        Map<String, Object> answer = new LinkedHashMap<>();
        answer.put("operation", review.operation());
        answer.put("file", review.file());
        answer.put("size_bytes", review.size());
        answer.put("destination", review.destination());
        return answer;
    }

    /** Runs a request and returns its result. */
    Map<String, Object> perform(HostRequest request, Object uploadBytes, Operation operation)
            throws Failure {
        try (Screens screens = new Screens(operation)) {
            return switch (request.capability()) {
                case "media.search" -> search(Search.read(request.input()), screens, operation);
                case "media.export" -> exportMedia(request, screens, operation);
                case "files.import" -> importFile(request.input(), screens, operation);
                case "files.export" -> exportFile(
                        FileExport.read(request.input(), uploadBytes), screens, operation);
                default -> throw new IllegalStateException();
            };
        }
    }

    // The input of each capability.

    private static Failure invalid(String message) {
        return Failure.error("invalid_input", message);
    }

    /** The members of an input object: text, except for the ones the caller checks itself. */
    private static Map<?, ?> members(Object value, Set<String> required, Set<String> optional)
            throws Failure {
        if (!(value instanceof Map<?, ?> members) || !members.keySet().containsAll(required)
                || !members.keySet().stream()
                        .allMatch(name -> required.contains(name) || optional.contains(name))) {
            throw invalid("the input does not have the fields of the capability");
        }
        return members;
    }

    private static String choice(Object value, String... allowed) throws Failure {
        for (String choice : allowed) {
            if (choice.equals(value)) {
                return choice;
            }
        }
        throw invalid("a field must be one of " + String.join(", ", allowed));
    }

    private static Instant date(Map<?, ?> filter, String name) throws Failure {
        if (!filter.containsKey(name)) {
            return null;
        }
        Instant date = filter.get(name) instanceof String text ? Validation.date(text) : null;
        if (date == null) {
            throw invalid(name + " must be an RFC 3339 date-time");
        }
        return date;
    }

    private static String filename(Map<?, ?> input) throws Failure {
        if (!input.containsKey("filename")) {
            return null;
        }
        if (input.get("filename") instanceof String name && Validation.isSafeName(name)) {
            return name;
        }
        throw invalid("filename is not a safe file name");
    }

    private record Search(Instant after, Instant before, boolean byDuration, int limit) {
        static Search read(Map<?, ?> input) throws Failure {
            members(input, Set.of("filter", "sort"), Set.of("limit"));
            Map<?, ?> filter = members(input.get("filter"), Set.of("media_type"),
                    Set.of("created_after", "created_before"));
            choice(filter.get("media_type"), "video");
            String sort = choice(input.get("sort"), "duration_desc", "created_desc");
            Object limit = input.containsKey("limit") ? input.get("limit") : Long.valueOf(20);
            if (!(limit instanceof Long count) || count < 1 || count > 100) {
                throw invalid("limit must be an integer from 1 to 100");
            }
            return new Search(date(filter, "created_after"), date(filter, "created_before"),
                    sort.equals("duration_desc"), count.intValue());
        }

        boolean takes(Video video) {
            Instant created = video.createdAt();
            return video.durationMs() >= 0 && video.durationMs() <= MAX_DURATION_MS
                    && video.width() >= 1 && video.width() <= MAX_DIMENSION
                    && video.height() >= 1 && video.height() <= MAX_DIMENSION
                    && video.size() >= 0 && video.size() <= Json.MAX_INTEGER
                    && !created.isBefore(Instant.EPOCH) && created.isBefore(YEAR_10000)
                    && (after == null || !created.isBefore(after))
                    && (before == null || !created.isAfter(before));
        }
    }

    private record MediaExport(String assetId, String filename) {
        static MediaExport read(Map<?, ?> input) throws Failure {
            members(input, Set.of("asset_id", "destination"), Set.of("filename"));
            choice(input.get("destination"), "guest_workspace");
            if (!(input.get("asset_id") instanceof String assetId)) {
                throw invalid("asset_id must be a string");
            }
            return new MediaExport(assetId, Capabilities.filename(input));
        }

        Review review(Video video) throws Failure {
            String name = filename != null ? filename : video.name();
            if (name == null || !Validation.isSafeName(name)) {
                throw Failure.denied("invalid_selection",
                        "the video has no safe file name; send a filename");
            }
            Operation.checkSize(video.size());
            return new Review("Copy a video to the guest", name, video.size(),
                    "the workspace of the guest");
        }
    }

    private record FileExport(String name, long size) {
        static FileExport read(Map<?, ?> input, Object uploadBytes) throws Failure {
            members(input, Set.of("copy_id", "relative_path", "destination"), Set.of("filename"));
            choice(input.get("destination"), "files_picker");
            String managed = input.get("copy_id") instanceof String copyId
                    && Validation.isGeneratedId(copyId)
                    && input.get("relative_path") instanceof String path
                    ? Validation.managedName(path, copyId) : null;
            if (managed == null) {
                throw invalid("relative_path must be copy_id/name");
            }
            if (!(uploadBytes instanceof Long size) || size < 0) {
                throw Failure.protocol("the guest did not say how large the file is");
            }
            Operation.checkSize(size);
            String filename = Capabilities.filename(input);
            String name = filename != null ? filename : managed;
            if (!Validation.isSharedStorageName(name)) {
                throw Failure.denied("invalid_selection",
                        "shared storage does not take this file name; send another filename");
            }
            return new FileExport(name, size);
        }

        Review review(String destination) {
            return new Review("Copy a file out of the guest", name, size, destination);
        }
    }

    // The capabilities.

    /** Makes sure of the media permission and returns how far it goes. */
    private String authorize(Screens screens) throws Failure {
        Access access = platform.mediaAccess();
        if (access == Access.NONE) {
            Decision decision = screens.open().requestMedia();
            access = platform.mediaAccess();
            if (access == Access.NONE && decision == Decision.NONE) {
                throw Failure.unavailable("authorization_failed",
                        "Android returned no decision about the video permission");
            }
            if (access == Access.NONE) {
                throw Failure.denied("user_refused",
                        "the user refused the video permission; it can be changed in the settings"
                                + " of the LegHost app");
            }
        }
        return access == Access.FULL ? "full" : "limited";
    }

    /** Fails when the permission went away after {@link #authorize}. */
    private void checkStillAuthorized() throws Failure {
        if (platform.mediaAccess() == Access.NONE) {
            throw Failure.unavailable("permission_revoked", "the video permission was taken away");
        }
    }

    private Map<String, Object> search(Search search, Screens screens, Operation operation)
            throws Failure {
        String authorization = authorize(screens);
        List<Video> videos = platform.videos(operation);
        checkStillAuthorized();
        if (videos == null) {
            throw Failure.unavailable("authorization_failed", "the media library gave no answer");
        }
        List<Video> matches = new ArrayList<>(videos);
        matches.removeIf(video -> !search.takes(video));
        for (Video video : matches) {
            assetIds.computeIfAbsent(video.id(), id -> {
                String assetId = Digests.randomId();
                videoIds.put(assetId, id);
                return assetId;
            });
        }
        Comparator<Video> order = search.byDuration()
                ? Comparator.comparingLong(Video::durationMs)
                : Comparator.comparing(Video::createdAt);
        matches.sort(order.reversed().thenComparing(video -> assetIds.get(video.id())));

        List<Object> assets = new ArrayList<>();
        for (Video video : matches.subList(0, Math.min(search.limit(), matches.size()))) {
            Map<String, Object> asset = new LinkedHashMap<>();
            asset.put("asset_id", assetIds.get(video.id()));
            asset.put("media_type", "video");
            asset.put("duration_ms", video.durationMs());
            asset.put("created_at", video.createdAt().toString());
            asset.put("width", video.width());
            asset.put("height", video.height());
            asset.put("size_bytes", video.size());
            assets.add(asset);
        }
        Map<String, Object> result = new LinkedHashMap<>();
        result.put("authorization", authorization);
        result.put("assets", assets);
        result.put("truncated", matches.size() > search.limit());
        return result;
    }

    /** The video of an export, with the permission checked first. */
    private Video video(HostRequest request, Screens screens, Operation operation)
            throws Failure {
        String assetId = MediaExport.read(request.input()).assetId();
        authorize(screens);
        Long id = videoIds.get(assetId);
        Video video = id == null ? null : platform.video(id, operation);
        if (video == null) {
            checkStillAuthorized();
            throw Failure.error("asset_not_found",
                    "no video has this id; ids end when the app restarts, so search again");
        }
        return video;
    }

    private Map<String, Object> exportMedia(HostRequest request, Screens screens,
            Operation operation) throws Failure {
        Video video = video(request, screens, operation);
        Review review = MediaExport.read(request.input()).review(video);
        Screen screen = screens.open();
        screen.confirm(review);
        checkStillAuthorized();
        screen.showProgress();
        try (Source source = platform.open(video, operation)) {
            Map<String, Object> result = send(source, review.file(), operation);
            checkStillAuthorized();
            result.put("authorization",
                    platform.mediaAccess() == Access.FULL ? "full" : "limited");
            result.put("media_type", "video");
            return result;
        } catch (IOException error) {
            throw Failure.ioFailure("the video could not be read");
        }
    }

    private Map<String, Object> importFile(Map<?, ?> input, Screens screens, Operation operation)
            throws Failure {
        members(input, Set.of("destination"), Set.of());
        choice(input.get("destination"), "guest_workspace");
        Screen screen = screens.open();
        Document document = screen.pickFile();
        screen.showProgress();
        String name = document.name();
        if (name == null || !Validation.isSafeName(name)) {
            throw Failure.denied("invalid_selection", "the file has no safe file name");
        }
        try (Source source = document.open(operation)) {
            Map<String, Object> result = send(source, name, operation);
            result.put("content_type", Validation.contentType(document.contentType()));
            return result;
        } catch (IOException error) {
            throw Failure.ioFailure("the file could not be read");
        }
    }

    /** Sends the source to the guest and describes the copy. */
    private Map<String, Object> send(Source source, String name, Operation operation)
            throws Failure, IOException {
        String copyId = Digests.randomId();
        Operation.Moved moved;
        if (source.size() >= 0) {
            Operation.checkSize(source.size());
            moved = operation.sendFile(copyId, name, source.stream(), source.size());
        } else {
            // The guest needs the size first, so a file from a pipe is staged here.
            try (Staging staging = platform.stage()) {
                long size;
                try (OutputStream out = staging.write()) {
                    size = operation.copy(source.stream(), out);
                }
                try (InputStream in = staging.read()) {
                    moved = operation.sendFile(copyId, name, in, size);
                }
            }
        }
        Map<String, Object> result = new LinkedHashMap<>();
        result.put("copy_id", copyId);
        result.put("relative_path", copyId + "/" + name);
        result.put("name", name);
        result.put("size_bytes", moved.size());
        result.put("sha256", moved.sha256());
        return result;
    }

    private Map<String, Object> exportFile(FileExport export, Screens screens,
            Operation operation) throws Failure {
        Screen screen = screens.open();
        // The folder comes first, so the user allows the copy to a place the review names.
        Folder folder = screen.pickFolder();
        if (!folder.isSupported()) {
            throw Failure.denied("invalid_selection",
                    "the folder belongs to a provider that is not supported; pick one of the"
                            + " device storage");
        }
        if (folder.contains(export.name())) {
            throw duplicate();
        }
        screen.confirm(export.review(folder.path()));
        screen.showProgress();
        Operation.Moved moved;
        try (Staging staging = platform.stage()) {
            try (OutputStream out = staging.write()) {
                moved = operation.receiveFile(out, export.size());
            }
            publish(folder, export.name(), staging, moved, operation);
        } catch (IOException error) {
            throw Failure.ioFailure("the app could not stage the file");
        }
        Map<String, Object> result = new LinkedHashMap<>();
        result.put("export_id", Digests.randomId());
        result.put("name", export.name());
        result.put("content_type", Validation.contentType(platform.contentTypeOf(export.name())));
        result.put("size_bytes", moved.size());
        result.put("sha256", moved.sha256());
        return result;
    }

    private static Failure duplicate() {
        return Failure.denied("duplicate_destination",
                "the folder already has a file with this name; nothing was replaced");
    }

    /** Writes the staged file under a temporary name, checks it, and gives it its own name. */
    private static void publish(Folder folder, String name, Staging staging,
            Operation.Moved moved, Operation operation) throws Failure {
        operation.check();
        String partName = name + "." + Digests.randomId().substring(0, 8) + ".part";
        NewDocument part = folder.create(partName);
        try {
            if (!part.isReplaceable()) {
                throw Failure.denied("invalid_selection",
                        "the folder does not let the app remove or rename a file");
            }
            try (InputStream in = staging.read(); OutputStream out = part.write()) {
                operation.copy(in, out);
                part.sync(out);
            } catch (IOException error) {
                throw Operation.writeFailure(error);
            }
            try (InputStream in = part.read()) {
                if (!moved.sha256().equals(operation.digest(in, moved.size()))) {
                    throw Failure.ioFailure("the written file differs from the file of the guest");
                }
            } catch (IOException error) {
                throw Failure.ioFailure("the written file could not be checked");
            }
            operation.check();
            if (folder.contains(name) || !part.rename(name)) {
                throw duplicate();
            }
        } catch (Failure | RuntimeException error) {
            if (!part.delete()) {
                throw Failure.ioFailure("the export failed, and the partial file " + partName
                        + " is left in the folder");
            }
            throw error;
        }
    }
}
