# Leg iOS host

`LegHost` is the native iOS host for leg. The phone shows it as **Leg Agent**.
It is a standalone Xcode project: it does not depend on the Rust workspace in
the repository root, and no proprietary `leg` source is compiled or linked into
it.

The host embeds one pinned revision of [iSH](https://github.com/ish-app/ish)
(`de5ab2c4b1039551203c1106e75f715cd917544b`, vendored under `vendor/ish`), the
pinned guest bundle and the pinned Alpine root. On launch it

1. reads the provider configuration and checks the device: the pinned
   runtime files, the architecture of the host and the free space of the
   app container,
2. verifies both pinned archives against their SHA-256 digests,
3. checks the guest bundle manifest, its file set, the ELF32 i386 headers of
   the five guest programs and the inner `SHA256SUMS`,
4. merges the verified Alpine root and the five guest programs into one
   staging archive and imports it into a fresh fakefs root with the vendored
   iSH importer,
5. verifies the imported root and publishes it as the persistent active root,
6. boots the vendored iSH runtime on that root, opens a pseudo terminal and
   runs `/usr/local/bin/leg-tui` on it, in `/root`, with
   `/usr/local/bin/leg-web` next to it for the chat.

## The screens

The app opens on the chat. On the first run there is no provider yet, so the
provider form comes first, with a button to About. The form offers the model
`claude-sonnet-5-6`, so the API key is enough; another model can be typed in
its place. Once it is saved, the chat opens and leg starts; no restart is
needed.

![A reply, a failed turn and the side list on the smallest and the largest iPhone](docs/chat-en-light.png)

![The same screens in Chinese and dark mode](docs/chat-zh-dark.png)

The button at the top left of the chat opens the side list:

| Row | Opens |
| --- | --- |
| A conversation | It, with its messages; the last one used comes first |
| Provider, Shortcuts | Their settings |
| Terminal | `leg-tui`, its keys and the image buttons; **‹ Chat** goes back |
| About | The notices, the privacy statement, the reset of the guest, and Diagnostics: the state and the root of the guest, the last failure, the counters, the versions |

The chat uses the [session API](#session-api). A new conversation starts in
`/root`. The guest keeps the conversations, those of `leg-tui` too, and the app
keeps the id of the open one, so it is there again after a relaunch. A turn that
runs goes on when another conversation is opened.

- Replies render Markdown: headings, lists, code, quotes and links. Their text
  can be selected and copied.
- The app speaks English and Simplified Chinese, after the language of the
  phone. The texts are in `LegHost/Localizable.xcstrings`; a new one needs its
  Chinese there, and `StringCatalogTests` fails without it. The texts call the
  actor "leg"; the same tests refuse "guest", "bounded" and "LegHost" outside
  Diagnostics, About and the terminal. Diagnostics such as
  `IOS_PROVIDER_CONFIG_MISSING` stay English.
- The chat follows dark mode and the text size of the phone. The terminal is
  always dark.
- A prompt sent while the guest starts waits in the app and goes out when the
  guest is ready.
- A failed turn shows its cause, with **Retry** and **Provider**. The error of
  leg is behind **Show the error**.
- iOS stops the guest in the background. The chat starts it again when the app
  is back. A turn that was cut is marked, and its prompt is sent again only with
  **Retry**.
- The guest does not record the partial text of a turn that did not succeed. The
  app keeps it in memory, so a relaunch loses it.
- A provider saved while the guest runs is used from the next prompt of the
  chat: the app starts the guest again first, which also ends a turn in the
  terminal.

### Examples and attachments

An empty chat shows up to four requests. Tap one to append it to the draft,
edit it, then tap **Send**. Requests need a configured provider and a running
guest to complete.

| Request | What it needs |
| --- | --- |
| Find recent videos in Photos | Allow Photos access when prompted. Limited access searches only shared videos. Denied or restricted access hides this request. |
| Import a file from Files | Pick a readable file in the system picker. The guest receives a managed copy. |
| Run a named Shortcut with text or JSON | Register an existing Shortcut under Shortcuts in the side list with its exact name and input kind. The examples use “Hello” or `{"message":"Hello"}`. Review and allow the run. |
| Run a named Shortcut with a file | Register it for File input. Pick a file to import, then allow the run. The copy temporarily replaces the clipboard contents. |

**Add Shortcut** opens registration when the list is empty. The Shortcuts screen lists
all registrations, including those that do not fit in the examples.

When the guest is ready, tap **+** to preview one item. **Photo** and **File**
send JPEG, PNG, GIF and WebP images as images. Other documents selected
through **File** are copied into the guest on Send and referenced by path.
The picker limit is 7,500,000 bytes. Include a message with a photo or file.
**Paste** adds literal clipboard text, which can also be sent alone. The
encoded message must fit in 64 KiB, including JSON escaping and metadata.

**Remove** drops the preview. An unsent preview survives a guest restart
in memory. Stopping before submission restores it with the draft.

A sent message shows the thumbnail of its photo, the name of its file, or that
it has pasted text. The session gives out neither the name nor the bytes of a
photo, so the app keeps the name and a small thumbnail in
`Library/Application Support/LegHost/sent-photos` (`SentPhotoStore.swift`), and
sends a photo only when that record is written. A photo from another client
shows as **Photo**. The mark of pasted text lasts until the app ends or another
conversation opens.

**Retry** sends no bytes: the guest has the photo in its session. If the guest
refuses the retry and the app no longer has the photo in memory, nothing is
sent, and the message asks to attach it again.

## The guest root

`leg-tui` uses the directory it starts in as the workspace of a new session,
so a new session gets `/root`. On the first run, Esc on the warning chooses
another workspace; in the picker of the sessions, `W` changes it. A session
that is opened again keeps its workspace. When `/root` cannot be opened, the
host logs it and the guest program starts in `/`.

The pinned Alpine root has no `bash`, and the guest program runs its
commands with `bash -lc`, so the provisioner stages a shim at
`/usr/local/bin/bash` in the guest that runs the shell the root does have
(`/bin/busybox sh`). The shim is part of the staging archive, so it is
verified with the other staged files, and a root that was imported before
the shim existed is imported again.

Importing a root deletes the one before it, with the sessions, the packages
and every other file in the guest. At launch the host decides by what differs:

| Difference | Root |
| --- | --- |
| The pinned archives or the compatibility contract in the marker, `/etc/leg/guest-bundle.json` | replaced |
| A guest program in `/usr/local/bin`, or the `bash` shim | replaced |
| The marker is missing or unreadable | replaced |
| The Shortcut Skill, `/root/.agents/skills/shortcuts/SKILL.md`, is missing, changed, or not the one in the app | kept; the Skill of the app is written into it |
| The name servers, `/etc/resolv.conf` | kept; the host writes the file again, see [Name servers](#name-servers) |
| Any other file | kept |

A change the user makes to the Shortcut Skill is therefore not kept. When the
Skill cannot be written, for example because `/root/.agents` is a file, the
host logs why, starts the guest on the same root, and tries again at the next
launch.

The terminal is [hterm](https://github.com/ish-app/libapps) in a `WKWebView`:
the guest output is written into it, the keyboard (software or hardware) is
forwarded to the guest terminal, and the terminal size is reported to the
guest with `TIOCSWINSZ`. A row of controls above the terminal sends the keys
the software keyboard has no way to send: escape, tab, the arrow keys and the
interrupt, so the guest program can be driven without a hardware keyboard. The
font of the terminal is scaled until the grid holds the 48 columns and 24 rows
the guest program needs, which leaves font size 12 or larger on an upright
iPhone 12 with the keyboard hidden. The guest keeps that minimum when the
software keyboard covers the screen. A font that proved too large is not tried
again until the terminal changes its size. The terminal has no scrolling of its
own: it returns to the current screen of the guest after every output and every
resize. `leg-tui` draws its first screen before it handles `SIGWINCH`, so the
host reports a changed size again: one second after the change and one second
after the next output of the guest. A second launch verifies the guest bundle
marker and the four fixed program paths and reuses the root instead of
importing it again.

The terminal input is not written to the device log: no `NSLog` or `os_log`
call in `ios/LegHost` takes the text or the bytes of the input, in any build
configuration. A write that went through whole is not logged at all, a short
write is logged with the two counts of the bytes, and a write that failed is
logged with the error code of the runtime. The transcript of a fixture run is
another thing: it records what the terminal showed, so an input the guest
echoes back is in it.

The path of a file or folder picked in Files is not in the device log either.
iOS writes the URL a process coordinates on to the log, so the host
coordinates on a temporary link, `tmp/claim-<uuid>`, that iOS resolves to the
picked item. With debug logging turned on, iOS still logs the path when the
app opens the security scope of the item; it does not keep those lines.

## Name servers

The host writes `/etc/resolv.conf` in the guest, and the pinned Alpine root has
none. `GuestNameServers` takes the name servers and the search domains that iOS
reports and writes the file before every session and after every change of the
network path, such as Wi-Fi to cellular. The guest reads the file at every
lookup, so no restart is needed. A root that an earlier build imported gets the
file the same way, without a new import.

- An IPv4 or IPv6 server gets one `nameserver` line. A link-local IPv6 address
  carries the number of its interface (`fe80::1%4`), and is left out when iOS
  gives none.
- When iOS reports no server, the file stays as it is until the next change.
- A change you make to the file is overwritten at the next write.
- iOS does not ask for local network access when the name server is on your
  network.

## The state of a session

The guest workspace and the session trail live in the app container, so they
survive a relaunch. The host never claims that it runs in the background:
iOS suspends the app whenever it wants to, and the host stops the session at
a boundary it controls instead.

| What | Where | What clears it |
| --- | --- | --- |
| The guest root | `Library/Application Support/LegHost/roots/root.active` | **About → Reset guest**, `-leghost-reset` in a Debug build, or removing the app |
| The workspace catalog of the guest | `<root>/data/root/.local/state/leg-ui` | `-leghost-fixture-reset` |
| The exchange trail of the guest | `<root>/data/tmp/leg-ios-fixture/exchange.jsonl` | `-leghost-fixture-reset` |
| The durable request ledger | `Library/Application Support/LegHost/test-artifacts/request-ledger.jsonl` | `-leghost-fixture-reset` |
| The trail of the stopped session | `Library/Application Support/LegHost/test-artifacts/exchange-trail.jsonl` | the next session that is stopped overwrites it |

An ordinary relaunch keeps all of them: the guest program finds the
workspace it was given, the trail of the last run is still there, and the
durable ledger still holds the requests of the run before it. The host never
sends the turn that was running again by itself.

A retry after an interruption keeps them as well. The reset control belongs
to the launch: the first chain of a launch uses it, and every chain after it
— a retry — keeps the catalog, the trail and the ledger of the run that was
stopped, so the evidence of a stopped turn is not thrown away.

### The lifecycle

The lifecycle of a session is one state machine with one gate. The chain of
operations that prepares, provisions, boots and starts the session runs to
its end or is cancelled, and no second chain starts while it runs. A retry
is only accepted from a failed, a stopped or an interrupted state.

When the app goes to the background, the host stops the session at the
boundary below. The one exception is an allowed Shortcut run that waits for its
callback: it holds the stop back, see [Shortcuts](#shortcuts).

1. the chain is cancelled,
2. the trail of the guest is written out to the test artifacts,
3. the output and the exit callbacks of the runtime are detached,
4. the thread of the output is joined, and the wait for it is checked,
5. the guest of the session is killed: every task of the guest is killed, and
   the terminal of the session is hung up, so a guest that reads the terminal
   wakes up and is killed before it runs another instruction of the guest —
   it cannot write to the trail of the guest anymore and it cannot run next
   to the session that comes next,
6. the fixture and the watcher of the trail are stopped — the connections of
   the fixture end the waits of the guest that wait for the answer of the
   provider — and the host waits for the guest to end,
7. the output of the session that stopped is cleared and the runtime releases
   the terminal of the guest — each of them exactly once,
8. the host shows `IOS_SESSION_INTERRUPTED` with the recovery guidance.

A task of the guest that waits for data sleeps in a read of the host, and the
kill of the guest does not end that wait on its own: the kill is pending until
the task runs the next instruction of the guest, and the task runs that
instruction only when its wait ends. The stop of the session ends the waits of
the guest with the things the host owns: the terminal of the session is hung
up, so a guest that reads the terminal wakes up, and the connections of the
fixture are closed, so a guest that waits for the provider wakes up.

The kernel ends the waits that are left: it walks the tables of files of the
tasks, and it ends the wait of every file that waits for data — the socket of
the guest is shut down, and a byte is written into the pipe of the guest, so
a task that reads one of them wakes up. The wake is given again in every round
of the wait, because a task that was running when the wake arrived waits
again right away, and the kill of a task is delivered only once. The kill is
pending while the task wakes up, and the kernel delivers the kill before the
guest runs another instruction, so the guest does not write to the trail of the
guest anymore.

The host does not read the files of a task of the guest. The files of a task
belong to the task, and the task frees them when it exits, so a host that
reads them while the task exits reads memory that is gone. The walk of the
files happens in the kernel, which keeps the table of files of a task alive
while it walks it, and which leaves a task that is on its way out alone.

The stop of a session and the retry after it can happen many times in a row.
The fixture test `testTheStoppedGuestCannotWriteAfterManyRetries` drives
three turns, stops every one of them and retries, with the allocator of the
host scribbling the memory it frees, so a use of memory that is gone shows
itself. Every cycle holds the same promise: the guest of the stopped session
does not run any more, and it does not write to the trail of the guest.

The waits of the boundary are checked. When the thread of the output did not
stop, or when the guest of the session did not stop, the host shows
`IOS_SESSION_NOT_STOPPED` and the session is not released: a guest that is
still alive would write to the trail of the guest and would run next to the
session that comes next, so no other session starts. The fixture is stopped
in that case as well, so the guest that is still alive does no provider work
anymore.

A callback of a session that was stopped belongs to a session that is gone
and is ignored. The workers of a session belong to the chain they were made
for as well: the thread of the output is joined before the next session
starts, and the watcher of the trail and the callback of the exit are
ignored when the chain that runs now is another one. The text and the
records of a stopped session never reach the session that runs now. When the
app comes back to the foreground with the terminal in front, the interrupted
state stays where it is and the user starts a new session with the retry
control. With the chat in front, the host starts the session itself. In both
cases the prompt of the turn that was running is not sent again.

## The vendored emulator

The pinned guest bundle is built for `i686-unknown-linux-musl`, and rustc
enables SSE2 for that target, so the guest programs contain SSE2
instructions. The vendored iSH emulator did not implement `movmskps`, so the
guest died with `SIGILL` before it drew anything. The instruction is
implemented in the vendored tree, and the change is listed in
[`vendor/ish/LOCAL_CHANGES.md`](vendor/ish/LOCAL_CHANGES.md). It is the only
instruction the pinned guest bundle needs that the vendored emulator was
missing.

The emulator also gave wrong results for `movlhps`, `movhlps` and `shufps`. A
guest since v0.52.8 uses `movlhps` and `shufps` to build strings, and it died
with `SIGSEGV` in its first turn. `GuestRuntimeKernelTests` checks the
corrected instructions. When the pin moves, run a turn in the emulator: a new
guest can use an instruction that no earlier guest used.

The same file lists the other changes the vendored tree carries. A
readlink of `/proc/<pid>/exe` for a task without an address space took the
emulator down, so the read now fails with `ESRCH` for such a task. A guest
that bounded its socket reads had its `setsockopt` refused with `EINVAL`,
because the emulator knew the timeout options by other numbers than a Linux
guest uses and because the timeout value is wider on the host than in the
guest; the two options now have the numbers a Linux guest uses and the
timeout is translated in both directions. The kernel ends the waits of the
tasks that wait for data, and it keeps the files of a task alive while it
walks them, so the stop of a guest does not race with the exit of a task. A
session that could not start is let go by the kernel as well: the task of the
session is marked as gone and its files are detached under the lock of the
tasks, so the walk of the files of the tasks leaves the task alone, and the
host touches no table of files of a task at all. A file of a table is
bounded by the table it is read from, and the files of a task that holds
none are shown as none, so a task that was let go cannot take the emulator
down. A task that exits detaches its files under the same lock of the tasks,
so the /proc cannot read the files of a task that is on its way out either.
The capability bridge endpoint is a vendored change too: `connect()` to the
fake socket inode the host provisions at `/run/leghost-bridge.sock` reaches
the host's listener.

## The capability bridge

The host serves `shortcuts.invoke`, `photos.search`, `photos.export`,
`files.import`, and `files.export` to `leg-bridge` in the guest. Before every
session it sweeps the stale endpoints of a killed host out of its app-owned
socket root (`tmp/lb` of the app, `/tmp/leghost-bridge-<uid>` in a
simulator), binds a fresh private Unix socket there, registers it with the
vendored iSH hook, and starts the guest with
`LEG_BRIDGE_HOST_SOCKET=/run/leghost-bridge.sock`; the hook makes that path a
socket inode in the guest and maps a `connect()` to it onto the listener. The
listener routes every capability through this one endpoint, answers one
request per connection, checks the RFC 8785 input digest, asks the user with an
alert before an export or a Shortcut run, and is torn down with the session. The
[capability bridge contract](../docs/capability-bridge.md#the-ios-host) has
the details: the start and teardown order, the Photos authorization matrix,
the Files containment checks, the no-replace commit, and the failure reasons.

When a completed command prints the successful response of a Photos export
or Files import to `guest_workspace`, chat shows a thumbnail below the command
for an image or video. Videos include their duration. Tap the card to open,
play or share the copy in Quick Look. Reopening the conversation reads the
managed copy again. If it is gone, chat marks it unavailable.

Before the guest starts, the host installs the bundled
`resources/skills/mobile-media-files` Skill into `data/root/.agents/skills`
of the active root (see [Skills v1](../docs/skills-v1.md)). A user Skill or a
changed package at that name is never overwritten. The host writes below
`data` directly, so it then records the package and its directories in the
fakefs database (`guest_runtime_adopt_host_tree`); the guest hides a file that
has no entry there. A failed record shows as `skill=unpublished`.

The state line shows `bridge=off|listening|closed`, the number of replies the
listener wrote, what the Skill install did, `sockets=<n>` (the socket
directories in the root after the last start or teardown), `swept=<n>` (the
stale ones the last start removed), and `endpoint=none|kept`: whether the
hook still records a guest endpoint it made after the listener closed.
`-leghost-bridge-off` (Debug builds) starts the guest without a listener,
`-leghost-bridge-listener-failure` makes the listener setup fail, and
`-leghost-bridge-endpoint-failure <faults>` injects endpoint faults, a comma
list of `hold` (the start fails after the runtime made the endpoint), `race`
and `replace` (a socket the runtime did not make takes the endpoint before or
after it made its own, and the start fails), `cleanup-lookup` (the cleanup
cannot look the endpoint up) and `cleanup-retry` (such a socket then replaces
the endpoint and the cleanup runs again). A listener that cannot start fails
the session with `IOS_BRIDGE_LISTENER_ERROR` before the guest program runs.

A normal stop, a failed start, and the background all tear the listener down
and leave `sockets=0` and `endpoint=none`; the next launch gets a fresh
endpoint on the same root, so the workspace and the trail stay. A
killed host leaves a stale socket that the next start sweeps. On a booted
simulator, `ios/tests/run-lifecycle-tests.sh` runs `BridgeListenerTests` with
the other host tests, and the bridge UI tests run with:

```bash
xcodebuild test -project ios/LegHost.xcodeproj -scheme LegHost \
  -sdk iphonesimulator -destination "platform=iOS Simulator,id=<udid>" \
  -parallel-testing-enabled NO \
  -only-testing:LegHostUITests/BridgeCapabilityUITests
```

The `Check bridge wiring` build phase (`scripts/check-bridge-wiring.sh`) fails
the build when a bridge source or test is missing from its target, the
bridging header does not expose the hook, or the app bundle lacks the Skill;
`scripts/build-ish-runtime.sh` fails when the runtime archive does not export
the hook.

## Image attachments

In the terminal opened from the side list, the row under the on-screen keys attaches an image to the
guest draft from **Photo** (the system Photos picker), **File** (the Files
picker), or **Paste image** (`UIPasteboard`). Text still pastes through the
keyboard as text.

- **Permissions.** The Photos picker runs out of process and returns only the
  picked image, so it needs no library access: a denied or limited library
  does not block it. A picked file is read only inside the security scope its
  provider grants; a scope that is no longer granted is `permission_revoked`
  ("pick it again"). iOS asks before Leg Agent reads another app's clipboard; a
  denied paste is `paste_denied` and names the Settings switch.
- **Formats and limits.** JPEG, PNG, GIF, and WebP, proven by magic bytes; a
  declared type that disagrees is `media_type_mismatch`. The picker converts
  HEIC and other photo formats to JPEG. One image is at most 10 MB
  base64-encoded (7.5 MB raw) and the waiting images at most 32 MB, the limits
  the guest draft enforces too.
- **Staging.** An accepted image is written to
  `Library/Application Support/LegHost/attachments/<generation>/<id>` through
  a partial file renamed into place, then listed with a preview, source marker
  and safe filename, MIME, size, **Insert**, and **Remove**. Cancel,
  permission, unreadable, invalid, overflow, and `staging_unavailable` stage
  nothing and show an actionable status.
- **Handoff.** The guest gets
  `LEG_HOST_ATTACHMENT_DIR=/tmp/leghost-attachments/<generation>`; `leg-tui`
  writes `.receiver-v1` there while it runs and removes it on exit, and
  **Insert** waits for it (`receiver_unavailable` otherwise), so a guest
  without a receiver never sees a notice. **Insert** copies the file into that
  directory, records it in the fakefs (`guest_runtime_adopt_host_tree`), and
  writes one bracketed paste: `leghost-attachment/v1 ` and JSON with the
  generation, an opaque `ios-<hex>` id, the source, the filename, MIME, byte
  length, and SHA-256. Every string is `\u`-escaped outside `[A-Za-z0-9._/-]`,
  so the notice holds nothing a shell expands or runs. Image bytes, host
  paths, and credentials never reach the PTY or the log. The image stays on
  the host until the receiver removes the handoff file; one not taken within
  3 s is retracted with the marker (`receiver_not_responding`), so a receiver
  that died without cleaning up gets no further notice. `leg-tui`
  resolves the id only in its own generation, checks length and SHA-256,
  removes the handoff file, and stages the image at the cursor through the
  managed catalog; another generation, a missing or changed file, or an open
  dialog is refused with a status and leaves no bytes.
- **Turns.** From there the draft follows the
  [companion client](../docs/companion-client.md) rules: one request identity
  per unchanged draft, so reconnect, resume, resend, and replay reuse the
  attachment SHA-256. A known text-only model fails before any provider call;
  an unknown model's image rejection is non-retryable `image_input_unsupported`
  naming the provider and model, and the draft keeps the image for removal or
  a model switch.
- **Cleanup.** Each session start sweeps both directories under a new
  generation; a stop, a failed start, and the background remove them, and the
  next start removes what a crash or termination left. A picker that returns
  after its session ended is `session_ended`. The catalog cleanup removes the
  images of a deleted guest session.

The pinned guest's `leg-tui` carries the receiver. The state line
shows `attachments=<n>` (images waiting) and `handoffs=<n>`.
`-leghost-image-fixture <scenario>` (Debug builds) replaces all three sources
with `png`, `jpeg`, `mismatch`, `unsupported`, `oversized`, `cancel`,
`denied`, `revoked`, or `unreadable`. `-leghost-fixture image` serves one
turn that the loopback fixture accepts only as text, one `image/png` block
of that fixture PNG (by SHA-256), and text, in that order, answered without
a tool round. The pinned `leg` sends exactly those three content
blocks; `ImageAttachmentsTests` runs with the host tests; the UI tests and the
device run:

```bash
bash ios/tests/run-fixture-tests.sh
bash ios/tests/run-fixture-tests.sh --class LegHostUITests/ImageAttachmentUITests \
  testImagesFromEverySourceReachTheGuestAsOpaqueNotices testARejectedImageStagesNothing \
  testAnInsertedImageReachesTheProviderAsOneOrderedTurn \
  testTheImageOfAModelThatTakesNoImageIsRefusedAndTheDraftIsKept
bash ios/tests/run-host-tests.sh
xcodebuild test -project ios/LegHost.xcodeproj -scheme LegHost \
  -destination 'platform=iOS,id=<device-udid>' -derivedDataPath build/dd-device
```

## Licensing

Everything in this directory is GPLv3 (see `LICENSE`) because it embeds and
adapts iSH, whose additional iOS terms are in `LICENSE.IOS`. See
`THIRD_PARTY_NOTICES.md` for the upstream revision and the vendored material.
The proprietary `leg` code stays outside this directory; the host runs `leg`
as a separate program inside the guest, never linked into the host binary.

## Pinned inputs

The host never follows a moving release at runtime: the two archives are
pinned by URL and SHA-256 in `LegHost/PinnedInputs.plist`, and the build
downloads exactly those files.

| Input | URL | SHA-256 |
| --- | --- | --- |
| leg ios-mobile bundle `v0.72.0` | `https://github.com/SHUKE-LABS/leg/releases/download/v0.72.0/leg-0.72.0-i686-unknown-linux-musl-mobile.tar.gz` | `4b1e340c2ac16b62e9bdfecd766a22a9d9a2d33fb44b052926b9e09c4ee9c76d` |
| Alpine i386 root `3.20.3` | `https://dl-cdn.alpinelinux.org/alpine/v3.20/releases/x86/alpine-minirootfs-3.20.3-x86.tar.gz` | `4c7ba1c9e6642692dd5cb302e5e58943221901f2e15991af7d5cb4ded80dc7b9` |

The guest bundle is the ios-mobile release asset, not the generic iSH bundle.
It holds exactly seven files: `leg`, `leg-tui`, `leg-web`,
`leg-ui-supervisor`, `leg-bridge`, `ish-compatibility-v1.json` and
`SHA256SUMS`. Its manifest has
to declare the `bundle_kind` `ios-mobile` and the `leg_version` of the pins,
the target `i686-unknown-linux-musl`, the architecture `i386`, the operating
system `linux`, the C library `musl`, the Alpine release `3.20.3`, the
platform `linux/386`, and for each of the five programs its size, its SHA-256
and the version command `<name> --version`. `SHA256SUMS` has to list every
other file exactly once and nothing else. The pins carry `bundle_kind` and
`leg_version` under `compatibility`, and the guest bundle marker records them,
so a root staged from another bundle is imported again. The host stages the
programs under `/usr/local/bin`.

## Session API

The host starts the guest's `leg-web` next to `leg-tui`, on a free port of
`127.0.0.1`. `GuestSessionClient.swift` lists, creates and selects sessions,
reads snapshots, submits prompts, stops a turn and follows the events through
its [HTTP API](../docs/leg-web.md). `ChatModel.swift` builds the chat on it.

The host reads the launch token from the output of `leg-web` and keeps it in
memory; the rest of that output is dropped. The token is in no log, file or
process argument, and a request without it gets `401`.

`leg-web` stops with the guest, in the background too. The next start of the
session has a new port and token, and the same client uses them. When `leg-web`
does not start or exits, every call throws a `GuestSessionError` within 10
seconds, the chat says that leg does not answer, and the terminal keeps working.

The tests run the pinned guest against the loopback fixture. They need a booted
simulator without a saved provider:

```
ios/tests/run-lifecycle-tests.sh --session-client
```

## Shortcuts

The running iOS host implements the `shortcuts.invoke` capability. Open
**Shortcuts settings**, enter the exact case-sensitive name of an existing
Shortcut, and choose whether it accepts text, a JSON object, or a file. The
host stores only this registration metadata. It never discovers, creates,
edits, enables, schedules, or silently runs personal automations.

The iOS bundle ships `resources/BridgeSkills/shortcuts/SKILL.md`. Provisioning stages
it at `/root/.agents/skills/shortcuts/SKILL.md`, where the existing Skills v1
discovery rules find it. The Skill calls only `shortcuts.invoke`; it asks for a
missing name or input, and an unknown name returns `denied` with the stable
reason `shortcut_not_registered` plus the registration instructions.

Every invocation shows an alert with the exact name and an input summary. After
**Allow** the host opens Apple's public
`shortcuts://x-callback-url/run-shortcut` endpoint. Text and JSON inputs use
`input=text` and `text`. A file input uses `input=clipboard`: the guest names
the file by the `copy_id` and the `relative_path` of a managed copy, the host
copies it into its own staging area, and the host puts one local-only item on
the clipboard for the Shortcuts app to read. The item carries the content of
the file under the type of the file and the name of the file; it holds no path
of the host. The alert names the file and says that the clipboard is
replaced. The item expires at the deadline of the run, and the host
removes it when the run ends, unless another app has written to the clipboard
since. A Shortcut reads the content of the file, not its name: iOS names the
item of the pasteboard itself, so an action that asks for the name of a file
answers `Clipboard <date>`. Text and JSON inputs and
callback results are capped at 32 KiB;
a run is capped at 25 seconds after the **Allow**.
Callback URLs carry a host-generated one-time state value rather than the
guest's request ID; unknown or stale callback states are ignored.
The host returns structured `ok`, `denied`, `cancelled`, `unavailable`, or
`error` statuses. Missing output,
unknown Shortcut, and an unavailable Shortcuts app map to
`error/missing_result`, `unavailable/shortcut_not_found`, and
`unavailable/shortcuts_unavailable` respectively. A file that is not a managed
copy is `denied/invalid_selection`, a file over the 256 MiB transfer limit is
`error/size_limit`, a copy that fails is `error/io_failure` or
`error/insufficient_space`, and a clipboard that does not take the item is
`error/pasteboard_failed`.

An allowed run opens the Shortcuts app, which puts LegHost in the background.
The host holds the session there with a background task until the last pending
run has its answer. A callback brings LegHost forward and the session goes on.
After a timeout or a cancel in the background the guest gets its answer first,
and then the session is interrupted as usual. iOS grants about 30 seconds in the
background; when it ends them before the answer, the session is interrupted at
once.

The adapter uses no private Shortcuts database entitlement and grants no
automatic permission. The **Allow** of the user is mandatory for every run, and
individual Shortcut actions may display Apple's own permission prompts. The
guest/model sees the registered name and the bounded text/JSON input shape it
requested, or the `copy_id` and `relative_path` of the managed copy it named
for a file, and the structured Shortcut result or error.
It never receives Shortcut source or an unregistered automation list.

The pinned SHA-256 is the `SHA256SUMS` entry the `v0.72.0` release publishes
for the ios-mobile asset. The build and `ios/tests/run-pinned-inputs.sh` fail
closed on an archive that does not match it.

## Prerequisites

- macOS with Xcode. CI builds with Xcode 27.3 and the iOS 27.3 simulator.
- `xcode-select` may point at the Command Line Tools; every build command sets
  `DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer`.
- A physical iOS device and a signing team for a device build. The device runs
  on an iPhone 12 are recorded in
  [`physical-device-validation.md`](physical-device-validation.md).
- An ELF linker for the i386 vDSO that the vendored runtime embeds: `ld.lld`
  (Homebrew `lld`) or the `rust-lld` that ships with a rustup toolchain. Xcode
  itself only ships `ld64`, which cannot produce an i386 ELF object.
- Network access for the `Fetch pinned inputs` build phase, unless the
  archives are staged already (see below).

## Declared support

| Setting | Value |
| --- | --- |
| Deployment target | iOS 16.0 (`IPHONEOS_DEPLOYMENT_TARGET`) |
| Device family | iPhone and iPad (`TARGETED_DEVICE_FAMILY = 1,2`) |
| Bundled identifier | `com.shukelabs.leg` |
| Signing | Automatic development signing (`CODE_SIGN_STYLE = Automatic`); a release is signed by [`scripts/archive-release.sh`](RELEASE.md) |
| Architectures | `x86_64` and `arm64` simulator slices, `arm64` device slice (the device slice is built and validated on an iPhone 12, iOS 18.6.2, see [`physical-device-validation.md`](physical-device-validation.md)) |

## Build

From a clean clone:

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
xcodebuild -project ios/LegHost.xcodeproj -scheme LegHost -sdk iphonesimulator \
    -configuration Release -derivedDataPath build/dd build
```

The build product is `build/dd/Build/Products/Release-iphonesimulator/LegHost.app`.
The derived data lands in `build/`, which the repository ignores.

Two script phases run before the sources are compiled:

- `scripts/build-ish-runtime.sh` compiles the vendored runtime for every
  architecture in `ARCHS` and archives it into `libish_runtime.a`, which the
  app links with `-force_load`. Upstream iSH builds the same runtime with
  meson, which needs meson, ninja and an LLVM toolchain that can target i386
  Linux; this script drives the stock Xcode clang instead and only needs an
  ELF linker for the vDSO. The same script builds the vendored libarchive into
  `libarchive.a`, which the guest root importer needs.
- `scripts/fetch-pinned-inputs.sh` downloads the two pinned archives,
  verifies their digests and stages them in `ios/resources/PinnedInputs/`,
  which is copied into the app bundle. A digest mismatch fails the build. The
  download cache is `ios/build/pinned-inputs`; set
  `LEGHOST_PINNED_INPUTS_DIR` to a directory that already holds the two
  archives to build without network access.

Xcode links one binary per architecture, so the link map is written per
architecture next to the app:
`build/dd/Build/Products/Release-iphonesimulator/LegHost-<arch>.linkmap`,
for example `LegHost-x86_64.linkmap`.

The commands below use the Release configuration. A Debug build puts its
products in `build/dd/Build/Products/Debug-iphonesimulator/` instead.

## Install and launch in the simulator

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
xcrun simctl boot "iPhone 17 Pro"
xcrun simctl install "iPhone 17 Pro" \
    build/dd/Build/Products/Release-iphonesimulator/LegHost.app
xcrun simctl launch "iPhone 17 Pro" com.shukelabs.leg
```

The first launch verifies the pinned inputs, imports the guest root and
starts `leg-web` for the chat and `leg-tui` in the terminal. It does not depend
on the standalone iSH app: the runtime it needs is compiled into the binary.

The provisioned root lives in the app container, under
`Library/Application Support/LegHost/roots`. To start over, remove the app
from the simulator and install it again:

```
xcrun simctl uninstall "iPhone 17 Pro" com.shukelabs.leg
```

That removes the active root, so the next launch imports it again. **About →
Reset guest** does the same at the next launch without removing the app.

A Release build reads no launch argument. In a Debug build `-leghost-reset`
removes the provisioned root before the host imports it again:

```
xcrun simctl launch "iPhone 17 Pro" com.shukelabs.leg -leghost-reset
```

The host runs `/usr/local/bin/leg-tui` in the guest. The simulator tests need
a guest program they can make spawn a helper process, so they launch a Debug
build with another program:

```
xcrun simctl launch "iPhone 17 Pro" com.shukelabs.leg \
    -leghost-program /bin/sh
```

A Debug build also takes arguments for that program, one per repeated
`-leghost-program-arg`, in order. The simulator tests run the bridge of the
bundle with them:

```
xcrun simctl launch "iPhone 17 Pro" com.shukelabs.leg \
    -leghost-program /usr/local/bin/leg-bridge -leghost-program-arg --help
```

## The physical device

The device build, the install and the launch, and the checklist of a run on an
iPhone 12 are in
[`physical-device-validation.md`](physical-device-validation.md). That file
records the evidence of every item of the checklist, and what a device run does
not cover.

## Signing a device build

The simulator build needs no signing identity. A device build uses automatic
development signing and needs a team, and the signing needs the GUI security
session of the console user: a plain ssh session cannot use its login
keychain, and `codesign` fails with `errSecInternalComponent`. Run the whole
device build in that session, with the complete command inside the wrapper:

```
u=$(id -u); n=$(id -un)
sudo -n launchctl asuser "$u" sudo -n -u "$n" env \
    DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer HOME="/Users/$n" \
    /bin/bash -c 'cd <repo> && xcodebuild -project ios/LegHost.xcodeproj -scheme LegHost \
        -sdk iphoneos -configuration Release -derivedDataPath build/dd-device \
        -destination "generic/platform=iOS" -allowProvisioningUpdates \
        DEVELOPMENT_TEAM=<team-id> build'
```

The project ships `DEVELOPMENT_TEAM` empty so no team id is committed; pass it
on the command line (or set it in Xcode for the local checkout). The install
and the launch work from a plain ssh session.

### The install, the launch and the uninstall on the device

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
xcrun devicectl device install app --device <device> \
    build/dd-device/Build/Products/Release-iphoneos/LegHost.app
xcrun devicectl device process launch --device <device> com.shukelabs.leg
xcrun devicectl device uninstall app --device <device> com.shukelabs.leg
```

The launch controls of a Debug build follow a `--`, or `devicectl` reads them as
options of its own:

```
xcrun devicectl device process launch --device <device> \
    com.shukelabs.leg -- -leghost-fixture success -leghost-provider anthropic
```

### The provider configuration of a device build

A build without the DEBUG controls reads the provider configuration from the
Keychain of the device, and a device without that item stops at the
configuration boundary with `IOS_PROVIDER_CONFIG_MISSING` before it touches
the guest root: nothing is provisioned, booted or started. The first-run setup
screen can create the item, and **Provider** in the side list can replace or
clear it. Saving a valid form resumes the normal preflight and guest launch;
clearing takes effect on the next launch. The guest path is also proved with
the DEBUG build and the loopback fixture.

### The tests on the device

The UI tests of the host run on a device as well, and they drive the same
paths a person drives on the phone: the touch, the software keyboard, the
rotation, the on screen interrupt and the turn against the fixture.

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
xcodebuild test -project ios/LegHost.xcodeproj -scheme LegHost \
    -destination 'platform=iOS,id=<device-udid>' \
    -derivedDataPath build/dd-device
```

A device suspends the app when the system wants the screen for something
else, and the host stops the session at its boundary when the app goes to the
background. A test that waits for minutes without touching the screen can
therefore see the interrupted state instead of the state it waits for.

## Simulator UI tests

The `LegHostUITests` target drives the app in a simulator. It covers the
first launch (the guest root is imported and the guest program starts), the
guest program drawing its screen, the keyboard reaching the guest, the
rotation changing the size the guest was told about, the on screen interrupt
ending the guest program without a hardware keyboard, repeatedly resizing
while the guest reaps short-lived commands, the exit of a helper process
leaving the session running, `leg-bridge --help` running in the
imported guest and exiting 0 while an unknown argument exits 2, and the
second launch reusing the verified root instead of importing it again.
`BridgeCapabilityUITests` sends a request from a guest shell to the listener
(it uses `files.list`, which the guest `leg-bridge` forwards and the host
does not serve, and expects `capability_unsupported` from the host),
checks `no_host_transport` without a listener, the listener's close after
a failed start, that a start failing after the endpoint was made leaves no
endpoint in the guest, that a socket the start did not make, at the endpoint
before or after it made its own, is not removed, and that a cleanup that
cannot look the endpoint up keeps its record, its retry leaves a socket that
replaced the endpoint, and the next start replaces the socket;
`SkillRelaunchUITests` checks the Skill install across a
relaunch, and that deleting `~/.agents` keeps the root and brings the Shortcut
Skill back.

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
xcodebuild test -project ios/LegHost.xcodeproj -scheme LegHost -sdk iphonesimulator \
    -destination "platform=iOS Simulator,id=<simulator-udid>" \
    -derivedDataPath build/dd
```

The tests need a booted simulator. Every test launches the app with the
`-leghost-reset` argument, so the host imports the guest root again; the
import takes a moment on a cold container. Every test of this class also
launches the app with `-leghost-provider anthropic`, because the host reads
its provider configuration before it touches the guest root and stops
without one.

The `LegHostFixtureUITests` class drives the app against the loopback fixture
instead. It launches the app with the fixture arguments, so it reuses the
verified guest root and does not import it again. Every fixture test starts
with `-leghost-fixture-reset`, so it starts from a known state.

The fixture class covers the success, the provider error, the unreachable and
the runtime failure scenarios, the missing and unsupported provider
configuration, first-run setup and field validation, cancellation and clear,
the relaunch that keeps the workspace, trail and requests, the background that
interrupts a turn, and the faults of the device that are reported before the
guest is touched.

The `LegHostTests` target holds the tests of the lifecycle and of the
preflight. They drive the state machine of the session and the checks of
the device with a host and a device they make up, so they need no guest:

```
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
ios/tests/run-lifecycle-tests.sh
```

One of them drives the kernel of the emulator that the app carries: it lets a
task go while the walk of the files of the tasks runs, and it repeats it, so
the walk of the files of the tasks cannot see the files of a task that is let
go. A walk that sees them keeps a table of files that is gone, and the run
ends in a crash. The other one lets a task go the way a task that exits
lets its files go, while the /proc walks the files of the task.

## Provider configuration

The host owns the provider configuration and reads it before it touches the
guest root: a missing or an unsupported configuration is reported before
anything is provisioned, booted or started.

The configuration is one Keychain generic password. On first launch the host
shows a setup form when the item is missing. The form accepts only the
Anthropic Messages provider, an API key, an absolute HTTP(S) base URL, a model
and a positive context-window token count. The model field starts with
`claude-sonnet-5-6`; an emptied field shows that model as its placeholder and
its guidance names it as the example. The context window starts at 200000 in
the closed **Advanced** part. The API key is a secure field and
never appears in diagnostics. Provider settings can replace or clear the item;
the running guest keeps its already loaded configuration, and the next launch
reads the newly stored item.

| Field | Value |
| --- | --- |
| Service | `com.shukelabs.leg.provider` |
| Account | `default` |
| Accessibility | `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` |

Its data is UTF-8 JSON with exactly these five keys:

```json
{"provider":"anthropic","api_key":"sk-ant-...","base_url":"https://api.anthropic.com","model":"claude-sonnet-5-6","context_window_tokens":200000}
```

`context_window_tokens` has to be a positive number. The host reports two
stable diagnostics:

| Diagnostic | Meaning |
| --- | --- |
| `IOS_PROVIDER_CONFIG_MISSING` | There is no item, or the item does not hold exactly the five keys with usable values. |
| `IOS_PROVIDER_CONFIG_UNSUPPORTED` | The item names `openai-chat-completions` or `openai-responses`. This host speaks the Anthropic Messages protocol. |

The guest gets the configuration as an allowlist: `TERM`, `HOME`, `PATH`,
`SHELL`, `TZ`, `LEG_PROVIDER`, `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`,
`LEG_MODEL` and `LEG_CONTEXT_WINDOW_TOKENS`. Nothing else of the host
environment reaches the guest, and no `LEGHOST_*` variable is ever passed on.

`TZ` is the offset of the phone when the guest starts, for example
`<+13>-13`, because the guest has no zone files. After a clock change or a
change of the time zone, `date` in the guest is right at its next start.

The save path validates the fields before calling Security. A new item uses
`SecItemAdd`; a replacement uses `SecItemUpdate` after the duplicate-item
response. A failed validation or update leaves the previous item unchanged.
Clear uses `SecItemDelete`, and an already absent item is treated as cleared.
The JSON data always contains exactly the five keys above. The API key is held
by the host setup form and loaded configuration, then passed in memory only as
the allowlisted guest environment's `ANTHROPIC_API_KEY`; it is not written to
the guest root, session trail, terminal transcript or ordinary logs.

## The checks before the guest root

The host reads the provider configuration first and checks the device next.
Both happen before the guest root is touched, so a run that fails one of
them never provisions, boots, starts a session or starts the fixture: the
counts of the run stay at zero.

The checks run in a fixed order, and the first one that fails is the
diagnostic the host shows:

| Order | Diagnostic | What it means | What to do |
| --- | --- | --- | --- |
| 1 | `IOS_PROVIDER_CONFIG_MISSING` | There is no item, or the item does not hold exactly the five keys with usable values. | Add the Keychain item. |
| 2 | `IOS_PROVIDER_CONFIG_UNSUPPORTED` | The item names `openai-chat-completions` or `openai-responses`. | Replace the item with an Anthropic one. |
| 3 | `IOS_RUNTIME_FILES_MISSING` | The pinned runtime files are not in the app bundle. | Remove the app from the device and install it again. |
| 4 | `IOS_RUNTIME_FILES_CORRUPT` | One of the pinned runtime files does not match its pinned digest. | Remove the app from the device and install it again. |
| 5 | `IOS_ARCHITECTURE_UNSUPPORTED` | The host runs on an architecture the pinned guest runtime does not support. | Run the host on an `x86_64` or an `arm64` host. |
| 6 | `IOS_STORAGE_INSUFFICIENT` | The app container holds less than 512 MB of free space. | Free space on the device and start the host again. |

Every diagnostic names itself and says what to do about it, and the status of
the host holds it under the `guest-status-detail` identifier.

The three checks of the device read the filesystem, the free space of the
container and the architecture of the host. They are injected, so the unit
tests hand the preflight the state of a device they make up.

The architecture of the host is the one the app was built for: the pinned
guest bundle runs on the emulator the app carries, and that emulator is built
for the architecture of the build. The name a device reports is a model
(`iPhone15,2`) and not an architecture, so the model is not what the check
looks at.

## The loopback fixture

The fixture serves the Anthropic Messages endpoint on `127.0.0.1`, so one
guest turn runs without a provider. It is a DEBUG-only fixture: it is
reachable through the launch arguments below, it keeps its configuration in
memory and it never becomes a place where a credential is stored.

### Launch arguments

| Argument | Meaning |
| --- | --- |
| `-leghost-fixture success` | The fixture answers the first request with a text and a `bash` tool call, and the second one with the final text. |
| `-leghost-fixture provider-error` | The fixture answers the first request with HTTP 500. |
| `-leghost-fixture unreachable` | The fixture holds its port and never listens on it, so the guest cannot reach it. |
| `-leghost-fixture delayed` | The fixture holds its answer back, so a turn stays running long enough for the host to be interrupted in the middle of it. |
| `-leghost-fixture chat` | The fixture answers any number of turns by the words of the prompt, see `LoopbackFixture.answerChat`. |
| `-leghost-provider anthropic` | The run is configured for the Anthropic Messages protocol. |
| `-leghost-provider openai-chat-completions` | The run is configured for a provider this host refuses. |
| `-leghost-provider openai-responses` | The run is configured for a provider this host refuses. |
| `-leghost-no-provider` | The run has no provider configuration at all. |
| `-leghost-provider-reset` | A DEBUG UI test clears the provider item once before its first launch; the retry after a successful setup keeps the newly saved item. |
| `-leghost-runtime-failure` | The guest runtime is asked for a program that is not there. |
| `-leghost-start-directory-missing` | The start directory of the session is not there, so the session starts in `/`. |
| `-leghost-fixture-reset` | The run starts from a known state: the catalog of the guest, the exchange trail and the durable ledger of the requests are cleared. The control belongs to the launch, so a retry after an interruption keeps the state of the run that was stopped. |
| `-leghost-interrupt-after-request` | The run stops the session as soon as the fixture accepts the request of the turn. The path is the one of the background, so the session is stopped at the boundary the host controls and the trail of the stopped turn is written out, without the app having to go to the background. |
| `-leghost-runtime-missing` | The run reports the pinned runtime files as missing. |
| `-leghost-runtime-corrupt` | The run reports the pinned runtime files as corrupt. |
| `-leghost-unsupported-architecture` | The run reports an architecture the guest cannot run on. |
| `-leghost-low-storage` | The run reports the container as too small for the import. |
| `-leghost-slow-start` | Debug builds only. The guest does not start until a test posts the Darwin notification `com.shukelabs.leg.slow-start.release` in the same simulator, so the test can type during the start. Without a release the start goes on after 120 seconds. For `hello there`, the chat fixture waits for `com.shukelabs.leg.chat.resume` after the first part and closes the connection if the signal never arrives. |

The environment variable `LEGHOST_TERMINAL=1` opens a Debug build on the
terminal instead of the chat. The UI tests of the terminal set it.

The fault controls replace the state of the device for one run, in memory
and for that run only. They are the way the simulator tests induce the
faults of the preflight without breaking the device.

The provider argument configures a fixture run in memory: the credential is
`IOS_FIXTURE_CREDENTIAL_SENTINEL`, the model is `claude-ios-fixture` and the
context window is `200000`. The provider-reset control is the only DEBUG test
control that clears the Keychain; ordinary fixture provider arguments never
write to the Keychain, user defaults or file system.

A run without the fixture talks to a closed port on the loopback interface,
so it stays on the device: a turn of such a run fails with a transport error
instead of reaching a provider. A DEBUG run without a Keychain item can use
the setup form, or one of the provider arguments for an in-memory fixture;
otherwise the host stops at the configuration boundary with
`IOS_PROVIDER_CONFIG_MISSING` before it touches the guest root.

A fixture run pins the turn down with these values, which the guest gets in
addition to the ones above:

```
LEG_MAX_TOKENS=256
LEG_MAX_TOOL_ROUNDS=1
LEG_MAX_RETRIES=0
LEG_RETRY_BASE_DELAY_MS=0
LEG_TIMEOUT_SECS=5
LEG_STREAM_IDLE_TIMEOUT_SECS=5
LEG_BASH_TIMEOUT_SECS=5
LEG_EVENT_LOG=/tmp/leg-ios-fixture/exchange.jsonl
NO_COLOR=1
```

The zero retry budget makes the number of provider requests the same on
every run. The delayed and the chat scenario raise the two timeouts of the
turn to 120 seconds, so the turn is still running when the host stops the
session. The chat fixture gives bash 100 seconds to cover the sequential
Files picker, Shortcut confirmation and invocation deadlines.

### The turn

With an empty catalog the guest program opens a draft in `/root`, shows the
first-run warning and then offers the composer. The simulator test

1. presses Esc on the warning, types `/tmp` and presses Enter to select
   another workspace,
2. presses Enter to acknowledge the first-run warning,
3. types `IOS_FIXTURE_TURN`,
4. presses the send control (`send`, Enter) the host offers above the
   terminal.

The host names the two programs of the pinned bundle to the guest program
(`--leg-bin` and `--supervisor-bin`). The guest program would otherwise find
them next to its own executable, which it looks up through `/proc/self/exe`;
the emulator cannot answer that read for the process it runs, so the host
spells the paths out instead.

A fixture run starts from a known state only when it is told to. The
`-leghost-fixture-reset` control removes the state the guest program keeps
between runs: the catalog of the guest program, so the run starts with a new
draft in `/root` and shows the first-run warning again, the exchange trail of
the last run, and the durable ledger of the requests, so the count of the
requests of the run is the count of that run. Without the control the run
keeps all of them: the guest program finds the workspace it was given, the
trail of the last run is still there, and the count of the requests is the
count of every run that came before. The control belongs to the launch: it
is used by the first chain of the process, so a retry after an interruption
keeps the state of the run that was stopped. The host creates the directory
of the trail either way, because the guest appends to the trail file and
does not make its directory.

The terminal is the same terminal in every phase of the host. The phases
hold it in views of a different shape, and a terminal without an identity
of its own would be a new terminal in every one of them: the web view
would be built again and the screen of the guest would be lost when the
session is interrupted. The identity keeps the one web view of the terminal
across the phases, so the screen of the guest stays on the screen when the
session is interrupted and when it is started again.

### The failure of a turn

A turn that fails is reported by the guest, and the host writes what the
guest reported into the terminal. The guest writes every turn to the
exchange trail, and a failed turn writes a `response_error` record with the
message the guest produced. The host reads that record while the run goes
on and writes the message into the terminal, where the guest speaks:

| Run | What the guest reported |
| --- | --- |
| Provider error | `provider server error (500, api_error): IOS_FIXTURE_PROVIDER_ERROR` |
| Unreachable | `transport error: ...` |

The host does not write the message itself: it writes the message the guest
recorded, so the class of the failure is the one the guest reported. The
terminal transcript of the run holds the message as well, because the
transcript records what the terminal showed. The host reads the trail of a
fixture run only.

The guest program of the pinned bundle does not render the failure of a turn
in the iOS host: the turn never ends there, so the guest program keeps
showing the turn as running. The guest does report the failure, in the
trail, and the host writes that report into the terminal.

The diagnostics the host produces itself are in the status of the host, under
the `guest-status-detail` identifier: `IOS_PROVIDER_CONFIG_MISSING`,
`IOS_PROVIDER_CONFIG_UNSUPPORTED`, `IOS_GUEST_RUNTIME_ERROR` and
`IOS_SESSION_NOT_STOPPED`. The runtime diagnostic is the host's own finding:
the guest program it was asked to run is not there. The guest program never
ran in that case, so the host writes the diagnostic into the terminal as
well, and the terminal stays on the screen when the guest could not start,
because it is the only place the run can show what went wrong:

| Run | What the terminal holds |
| --- | --- |
| Provider error | `provider server error (500, api_error): IOS_FIXTURE_PROVIDER_ERROR` |
| Unreachable | `transport error: ...` |
| Runtime failure | `IOS_GUEST_RUNTIME_ERROR: the guest program could not be started ...` |

### What the fixture observes

The host shows the counts of the run and the fixture observation under the
`guest-fixture-state` identifier, and the tests read them from there:

| Run | State |
| --- | --- |
| Success | `provision=1,boot=1,session=1,requests=2,statuses=200,200,validation=ok` |
| Provider error | one request with the status 500 |
| Unreachable | no accepted request |
| Missing configuration | no provisioning, no boot, no session, no listener and no request |
| Unsupported provider | the same as the missing configuration |

The state holds `tasks` as well: the number of tasks of the guest that run,
read when the session starts and when it stops. A session that was stopped
holds `tasks=0`, because the guest of the session was stopped and waited
for; a session that runs holds the tasks of its guest.

The fixture validates every request in memory: the method, the path, the
`stream` flag, the credential and the order of the requests. The second
request has to carry the tool result of the `bash` call, and a third request
is refused. The observation holds counts, statuses and the validation
result only; a request header, a request body and the credential are never
written down.

### The artifacts

A fixture run writes these artifacts, all inside the app container:

| Artifact | Path |
| --- | --- |
| Terminal transcript | `Library/Application Support/LegHost/test-artifacts/terminal-transcript.log` |
| Request ledger | `Library/Application Support/LegHost/test-artifacts/request-ledger.jsonl` |
| Trail of the stopped session | `Library/Application Support/LegHost/test-artifacts/exchange-trail.jsonl` |
| Application log | the `LegHost` entries of the system log |
| Guest file system | `Library/Application Support/LegHost/roots/root.active/data` |
| Exchange trail | `tmp/leg-ios-fixture/exchange.jsonl` in the guest file system |

The request ledger holds one JSON object per accepted request, and nothing
else: the turn the request belongs to, the ordinal of the request in that
turn and the status it was answered with. No body, no header and no
credential ever reaches it. The ledger is cumulative: a second run of the
host reads the requests of the first one, so a run that starts again cannot
hide a duplicate behind a fresh counter. The number of requests the host
shows under `guest-fixture-state` is the number of the ledger.

### The verification command

```
ios/tests/run-fixture-verification.sh
```

The script runs six scenarios in the booted simulator: the success
scenario, the provider error scenario, the unreachable scenario, the runtime
failure scenario, the relaunch run and the background run. Every scenario
gets a simulator of its own, and the artifacts of every run are scanned for
the configured credential. The script fails when the credential shows up in
any of the artifacts, when the turn did not reach the fixture and when the
transcript of a run does not hold the marker of that run.

| Scenario | The transcript of the run holds |
| --- | --- |
| Success | `IOS_FIXTURE_STREAM_TEXT`, `IOS_FIXTURE_FINAL_RESPONSE`; the exchange trail holds `IOS_FIXTURE_TOOL_RESULT` |
| Provider error | `provider server error (500, api_error): IOS_FIXTURE_PROVIDER_ERROR` |
| Unreachable | `transport error:` |
| Runtime failure | `IOS_GUEST_RUNTIME_ERROR` |

The relaunch run starts the app twice, and the script checks the durable
ledger of the requests across the two processes: it holds the two requests
of the first turn and nothing else, so the turn was not sent again. The
background run stops the session in the middle of the turn, and the script
checks the trail the host wrote out when it stopped it. The stopped guest
run stops the session and starts the host again, and the script checks that
the trail of the guest holds the records of the stopped turn only: the guest
of the stopped session was stopped and waited for, so it did not write to
the trail of the guest after the interruption.

The exchange trail of a run is only there when the guest program ran, so the
runtime failure run has no trail to scan.

Pass `--udid <simulator udid>` to pick the simulator, and `--skip-run` to
scan the run that is already in the simulator: the script runs no scenario
then, and it scans the four artifacts of the last run.

### The fixture tests

```
ios/tests/run-fixture-tests.sh
```

The script runs every fixture test with a simulator of its own. The
accessibility server of a simulator wedges when a long run of the tests
drives the app again and again, and the test that follows the wedge fails
with an accessibility timeout instead of an assertion, so every test starts
from a simulator that was booted for it. Pass the names of the tests to run
only some of them. The script runs the build of `xcodebuild build-for-testing`
in `build/dd`; `--class LegHostUITests/BridgeCapabilityUITests <test ...>`
runs bridge tests the same way, as the `ios-bridge-lifecycle` CI job does.
When `xcodebuild` stops on its own result bundle before the test starts, the
script removes that bundle and runs the test once more.
When an iOS job of CI fails, its artifact also has the crash reports (`.ips`)
that LegHost left during that job; `ios/tests/collect-crash-reports.py` picks
them.

The Files cases in `ChatUITests` open the native picker. On a fresh simulator,
place `Example.txt` containing `chat document` and `ios/tests/Pattern.png` in the root
of On My iPhone before running them. The `ui-chat-actions` shard seeds both
before the first reboot. The fixture runner adds `ios/tests/ThirtySeconds.mp4`
to Photos for the video card test.


## Host fixtures

The provisioner is covered by host side fixtures that need neither the
network nor a simulator: they build their own pinned inputs and exercise the
valid path, a root kept and repaired when its Shortcut Skill is missing,
changed, outdated or blocked, a one byte corruption of each input, every bundle off the
ios-mobile contract (a missing manifest, `leg-web` or `leg-bridge`, an extra file, the
generic bundle, a wrong target, `leg_version`, `bundle_kind` or version
command, a manifest digest that disagrees with the archive, a malformed,
incomplete, duplicate, unknown or self-listing `SHA256SUMS`, a program that
is not an ELF32 i386 binary), a failed import, stale staging state, a
corrupted active root, a marker that records another `bundle_kind` or
`leg_version`, a root without `leg-bridge`, and the verified reuse of an
existing root.

```
ios/tests/run-host-tests.sh
```

The provider configuration of the host has its own fixtures. They hand in
the call into the Security framework, so they need neither a Keychain nor a
simulator, and they cover the query and write attributes, exact JSON, field
validation, replacement/clear, update failure preservation and the two
diagnostics:

```
ios/tests/run-provider-tests.sh
```

The same provisioner runs against the real pinned archives:

```
ios/tests/run-pinned-inputs.sh
```

## Checking what is linked

The host must contain the vendored iSH runtime and no proprietary leg code.
Run these from the repository root after the Release build above:

```
app=build/dd/Build/Products/Release-iphonesimulator/LegHost.app

nm -a "$app/LegHost" | grep -E '_fiber_enter|_emu_'
grep -c 'libish_runtime.a(' \
    build/dd/Build/Products/Release-iphonesimulator/LegHost-x86_64.linkmap
nm -a "$app/LegHost" | grep -iE 'leg_tui|leg_ui|leg_web|shukelabs'
grep -iE 'leg_tui|leg_ui|src/main\.rs|companions/' \
    build/dd/Build/Products/Release-iphonesimulator/LegHost-*.linkmap
```

The first two commands show the vendored runtime: its symbols in the host
binary and its objects in the link map. The last two must print nothing,
because no proprietary leg crate or source is linked into the host. The host
names the five guest programs by file name, so the strings `leg-tui` and
`leg-bridge` are in the binary; they are the names of the programs the guest
root must hold, not code of them.

## TestFlight, privacy and limits

The app is installed from TestFlight, or from a build of this directory. It is
not on the App Store, and acceptance by App Review is Apple's decision.
[`RELEASE.md`](RELEASE.md) has the release command, the device checklist, the
manual steps and the known bugs of the candidate. [`PRIVACY.md`](PRIVACY.md)
says what leaves the device, what stays on it and how to delete it.

| Permission | Asked when |
| --- | --- |
| Photo library, full or limited | the guest first searches or copies a video |
| Local network | the provider address or a guest command names a device on the network |
| Paste from another app | you tap **Paste image** |

**About** shows the version, the notices and the privacy text, and resets the
guest. The runtime mounts the guest root once per process, so the reset happens
at the next start. It deletes the guest root and keeps the provider item and the
registered Shortcuts.

The host does not create, edit, enable or schedule Shortcuts, does not edit,
delete or share photos, and does not keep the guest running in the background.
It speaks only the Anthropic Messages protocol; the OpenAI wire variants are
covered as the rejection cases of the fixture.
