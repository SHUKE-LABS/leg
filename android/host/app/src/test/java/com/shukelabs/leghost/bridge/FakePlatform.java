package com.shukelabs.leghost.bridge;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.concurrent.CompletableFuture;

/** A device whose library, folder, and user the test sets. */
final class FakePlatform implements Platform {
    volatile Access access = Access.FULL;
    volatile Decision decision = Decision.ANSWERED;
    /** The access after the user answered a permission request. */
    volatile Access accessAfterRequest = Access.NONE;
    volatile List<Video> videos = new ArrayList<>();
    volatile byte[] content = "a video".getBytes();
    /** What a file holds, when it is not {@link #content}. */
    volatile InputStream stream;
    volatile String pickedName = "notes.txt";
    volatile boolean piped;
    volatile boolean screenAvailable = true;
    volatile boolean folderSupported = true;
    volatile boolean writeFails;
    /** The device has no space for the copy the host stages. */
    volatile boolean stagingFails;
    volatile boolean deleteFails;
    /** What the user does when a review is shown; it can fail, or wait on the operation. */
    volatile Answer confirm = operation -> {};
    /** What happens while the library is read. */
    volatile Runnable onVideos = () -> {};

    /** Everything the platform was asked to do, in order. */
    final List<String> calls = java.util.Collections.synchronizedList(new ArrayList<>());
    final Map<String, byte[]> folder = java.util.Collections.synchronizedMap(new TreeMap<>());

    interface Answer {
        void run(Operation operation) throws Failure;
    }

    /** The user looks at the screen and does nothing. */
    static void ignore(Operation operation) throws Failure {
        operation.await(new CompletableFuture<Void>());
    }

    @Override
    public Access mediaAccess() {
        return access;
    }

    @Override
    public List<Video> videos(Operation operation) {
        calls.add("videos");
        onVideos.run();
        return videos;
    }

    @Override
    public Video video(long id, Operation operation) {
        return videos.stream().filter(video -> video.id() == id).findFirst().orElse(null);
    }

    private Source source() {
        calls.add("open");
        InputStream bytes = stream != null ? stream : new ByteArrayInputStream(content);
        long size = piped ? -1 : content.length;
        return new Source() {
            @Override
            public long size() {
                return size;
            }

            @Override
            public InputStream stream() {
                return bytes;
            }

            @Override
            public void close() {}
        };
    }

    @Override
    public Source open(Video video, Operation operation) {
        return source();
    }

    @Override
    public void checkScreen() throws Failure {
        if (!screenAvailable) {
            throw Failure.unavailable("picker_unavailable", "no screen");
        }
    }

    @Override
    public String contentTypeOf(String name) {
        return name.endsWith(".txt") ? "text/plain" : null;
    }

    @Override
    public Staging stage() {
        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        return new Staging() {
            @Override
            public OutputStream write() {
                return stagingFails ? new OutputStream() {
                    @Override
                    public void write(int value) throws IOException {
                        throw new IOException("write failed: ENOSPC (No space left on device)");
                    }
                } : bytes;
            }

            @Override
            public InputStream read() {
                return new ByteArrayInputStream(bytes.toByteArray());
            }

            @Override
            public void close() {}
        };
    }

    @Override
    public Screen openScreen(Operation operation) throws Failure {
        checkScreen();
        calls.add("screen");
        return new Screen() {
            @Override
            public void confirm(Review review) throws Failure {
                calls.add("confirm " + review);
                confirm.run(operation);
            }

            @Override
            public Decision requestMedia() {
                calls.add("permission");
                access = accessAfterRequest;
                return decision;
            }

            @Override
            public Document pickFile() {
                calls.add("pick file");
                return new Document() {
                    @Override
                    public String name() {
                        return pickedName;
                    }

                    @Override
                    public String contentType() {
                        return "text/plain; charset=utf-8";
                    }

                    @Override
                    public Source open(Operation running) {
                        return source();
                    }
                };
            }

            @Override
            public Folder pickFolder() {
                calls.add("pick folder");
                return new FakeFolder();
            }

            @Override
            public void showProgress() {}

            @Override
            public void close() {
                calls.add("closed");
            }
        };
    }

    private final class FakeFolder implements Folder {
        @Override
        public boolean isSupported() {
            return folderSupported;
        }

        @Override
        public String path() {
            return "Movies/picked";
        }

        @Override
        public boolean contains(String name) {
            return folder.containsKey(name);
        }

        @Override
        public NewDocument create(String partName) {
            calls.add("create");
            folder.put(partName, new byte[0]);
            return new NewDocument() {
                @Override
                public boolean isReplaceable() {
                    return true;
                }

                @Override
                public OutputStream write() {
                    return new ByteArrayOutputStream() {
                        @Override
                        public void close() {
                            folder.put(partName, toByteArray());
                        }
                    };
                }

                @Override
                public void sync(OutputStream out) throws IOException {
                    if (writeFails) {
                        throw new IOException("write failed: ENOSPC (No space left on device)");
                    }
                }

                @Override
                public InputStream read() {
                    return new ByteArrayInputStream(folder.get(partName));
                }

                @Override
                public boolean rename(String name) {
                    folder.put(name, folder.remove(partName));
                    return true;
                }

                @Override
                public boolean delete() {
                    return !deleteFails && folder.remove(partName) != null;
                }
            };
        }
    }
}
