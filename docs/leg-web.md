# Leg Web host

`leg-web` is the local HTTP companion for browser clients. It embeds its
bootstrap page, controller, registered theme views, templates, and styles in
the binary; running it needs no Node runtime, CDN, or external service. The
experimental interface in #84 can use the API below without adding HTTP
dependencies to core `leg`.

`npm i -g @shukelabs/leg` provides `leg`, `leg-tui`, and `leg-web`. Run
`leg-web` to open its browser interface, or `leg-web --no-open` to print the
launch URL without opening a browser. The platform package bundles the native
`leg` and supervisor, so no `LEG_UI_SUPERVISOR_BIN` setting is needed.
`leg-web --version` prints the companion's Cargo package version.

## Experimental trial bundle

Build a self-contained Linux or macOS bundle from the repository root with
`bash scripts/build-web-trial.sh --output /tmp/leg-web-trial-build`. The build
uses the root and companion lockfiles separately, and includes the compatible
native binaries, dependency notices, the quickstart, the fixture, and the
shared task/report materials. CI uploads `leg-web-experimental-<platform>-<revision>`
artifacts after its Linux/macOS and Chromium/Firefox checks pass. The artifact
contains trial fixtures and reporting materials in addition to the Web binary
also shipped by the regular release and npm packages. See
the [bundle quickstart](../companions/leg-web/trial/QUICKSTART.md) for
prerequisites, fixture setup, start/stop, and removal.

## Start and trust boundary

Build `leg`, `leg-ui-supervisor`, and the Web host, then start it:

```sh
cargo build --locked --bin leg
cargo build --locked --manifest-path companions/Cargo.toml -p leg-ui-client --bin leg-ui-supervisor
cargo build --locked --manifest-path companions/Cargo.toml -p leg-web
companions/target/debug/leg-web --no-open \
  --leg-bin "$PWD/target/debug/leg" \
  --supervisor-bin "$PWD/companions/target/debug/leg-ui-supervisor"
```

The host binds only `127.0.0.1`, on port `13579` by default, so the address
stays the same across restarts. `--bind 127.0.0.1:<port>` picks another port,
and `--bind 127.0.0.1:0` asks the OS for a free one; non-loopback addresses are
rejected. If the port is taken, startup fails with a `--bind` hint instead of
moving to another port. It prints the actual address and a one-time launch
URL. By default it opens that URL in the system browser; pass `--no-open` to
keep startup in the terminal. `--state-dir`, `--leg-bin`, and `--supervisor-bin` select the shared
catalog and native executables. `--event-buffer` and `--receipt-limit` set
the retention sizes; defaults are 256 and 128. Run `leg-web --help` for the
launch warning:

> Leg can run shell commands and modify files as your OS user. The workspace is its working directory, not a sandbox.

The host takes a kernel-released process lock in the canonical catalog
directory. A second host for that catalog exits with an already-running
diagnostic before it can start a leg child. Provider credentials remain in the
launching environment and are never stored by the Web host.

## Launch token

Each host creates a cryptographically random 256-bit token. The token appears
once in the printed launch URL's fragment. URL fragments are not sent in HTTP
requests. The embedded page moves the token to that tab's `sessionStorage` and
removes the fragment from the address bar. Browser API calls send it in an
`Authorization: Bearer` header. The Web UI uses authenticated `fetch`
for event streams; native `EventSource` cannot set that header.

The token is not stored in the catalog, receipts, static assets, query strings,
server logs, or API responses. It rotates when the host restarts. There is no
CORS policy. The host checks every request's Host against the bound loopback
authority, rejects hostile Origin values, and requires the exact same Origin
for mutations. Static assets have no token and contain no session data.

## API

Every `/api/` request requires the launch token and the actual loopback Host.
Mutations also require the exact same-origin `Origin`. JSON bodies are limited
to 64 KiB and reject unknown fields. Errors use stable short codes and do not
echo credentials, paths, request bodies, or tokens.

| Method and path | Purpose |
| --- | --- |
| `GET /api/sessions` | List catalog sessions and parsed trail state. |
| `POST /api/sessions` | Create a draft with optional `name` and an absolute or `~` workspace path. |
| `GET /api/fs/dirs?path=<abs-or-~>` | List immediate subdirectories at a host path, including the resolved path and parent. |
| `POST /api/sessions/select` | Select a known session for a `tab_id`; selection is host memory only. |
| `GET /api/sessions/{id}` | Read one session. |
| `PATCH /api/sessions/{id}` | Rename or clear a session name. |
| `PUT /api/sessions/{id}/workspace` | Set an existing workspace from an absolute or `~` path while idle. |
| `GET /api/sessions/{id}/snapshot` | Read the authoritative session, host turn ID, cursor, next request ID, active provisional state, and last receipt. |
| `POST /api/sessions/{id}/attachments` | Upload one multipart `file` image and return only `{ id, media_type, byte_len, sha256 }`. |
| `DELETE /api/sessions/{id}/attachments/{attachment_id}` | Remove one staged image owned by the session. |
| `POST /api/sessions/{id}/submit` | Submit `{ "request_id": N, "prompt": "...", "attachments": ["upload-..."] }`; `attachments` is an optional ordered list of opaque IDs. The host resolves and validates their MIME, length, and digest from staged bytes. |
| `POST /api/sessions/{id}/stop` | Idempotently stop the host-owned run through the shared driver. |
| `GET /api/sessions/{id}/events?after=N` | Reconnect to authenticated server-sent events using `fetch`. |

The host never exposes a shell or arbitrary file operation. Workspace input
accepts absolute paths and leading `~`, `~/`, or `~\` paths; `~user` forms and
other relative paths are rejected. The directory endpoint returns only
immediate subdirectory names, with hidden directories sorted last. Workspace
selection records a canonical existing directory; leg uses it as its working
directory, not as a sandbox. Session listing, locking, trail parsing, cwd
validation, and process ownership reuse `leg-ui-client`.

### Images and staged content

The composer supports the **Attach image** picker, an image drop on the
composer, and image items from `ClipboardEvent`. Supported formats are JPEG,
PNG, GIF, and WebP. Text clipboard paste remains ordinary textarea paste.
The browser shows a local object-URL preview, filename, MIME type, byte size,
and an explicit remove action; object URLs are revoked when removed or when a
session is left. The host checks magic bytes against the declared MIME, stores
bytes in a private `0600` file under the catalog-managed session directory,
and returns no path, upload token, or image bytes.

The fixed limits are 10,000,000 base64 bytes per image, 32,000,000 encoded
image bytes per request, and the equivalent 7,500,000 raw-byte upload bound.
Staged files expire after 24 hours and are removed on terminal cleanup,
rejected sends, restart recovery, or session disappearance. A turn that leg
could not start keeps its staged files, so the next send can use them. Upload
and submit
errors use bounded codes such as `attachment_mime_invalid`,
`attachment_too_large`, `attachment_expired`, and `attachment_missing`; an
invalid or expired image is shown to the user and is never silently stripped
or resent as text.

Submit JSON carries only prompt text, request ID, and ordered opaque
attachment IDs. The host resolves the staged bytes; its content fingerprint
includes ordered image MIME, byte length, and SHA-256 digest while ignoring
ephemeral attachment IDs. A reused request ID with the same text and image
content replays even when the image was re-staged under a fresh ID; changed
text or image content conflicts. When staged bytes have already been cleaned,
an exact-ID terminal replay still returns the recorded receipt. Lost-response
reconciliation and **Retry same send** preserve the exact request ID and image
identity. Recorded **Retry turn** uses the catalog's private authoritative
trail to re-stage the same image bytes after ordinary staged files have been
cleaned, while leaving an independently edited composer draft untouched.
Provider capability failures remain explicit: known unsupported provider/model
combinations fail locally as `image_input_unsupported`, and an explicit
unsupported-image response from an unknown/custom model is not retried or
downgraded. The attachment remains available through the recorded trail for an
explicit model choice or removal.

## Submission and event recovery

The snapshot supplies the next per-session monotonically increasing request
ID. The host persists its high-water mark and an accepted receipt before it
starts native leg work. For a draft, acceptance also reserves the native
`sess-...` ID and records its alias before startup; the accepted receipt may
still name the draft until `turn_start` confirms the binding. Snapshot and
event requests using that draft ID continue to resolve to the bound session,
so a reconnect can recover the native ID from the snapshot. Binding and
catalog work run outside the Tokio request worker and outside other sessions'
acceptance locks. A retry with the same ID and durable content fingerprint
returns the existing receipt; using that ID with different text or image
content conflicts. New work for the same
logical session while a run is active is busy. IDs older than the retained
receipts remain stale because the high-water mark is durable. Receipts are
bounded to 128 per session by default; prompts are not copied into host state.

An unrelated bound session can accept and start while a draft is waiting for
its `turn_start`; a second draft can also receive its durable accepted receipt
while native session creation is serialized. Stop reaches a run during startup
or binding, and a late binding cannot restart a stopped run. A failed start or
host restart leaves an incomplete receipt for snapshot and event recovery; the
host never silently resubmits it.

A startup failure means that leg ended before it sent its first event, for
example because `LEG_CONTEXT_WINDOW_TOKENS` holds a value leg cannot parse.
The receipt then has the reason `startup_failed` and a `message` with leg's
own explanation. The
message puts leg's `error:` line before any warnings, hides credential values,
and is limited to 600 characters. A run that you stop is not a startup
failure, nor is one that ends after its first event.

Each accepted run receives a host turn ID. Host event cursors increase
monotonically per session and are persisted before an event is published. The
in-memory event buffer retains the newest 256 events by default. Reconnect with the last
seen cursor catches up without duplicates. If that cursor has expired, the
host sends a `reset` event with a current snapshot and cursor. While a run is
active, snapshots include provisional text and tool state; after completion,
the shared catalog's parsed trail is authoritative.

The receipt and host event stream do not infer success from EOF or a closed
browser connection. Completion comes from the shared driver's validated
response and process status. A lost HTTP response can be retried using the
same request ID. Closing a browser tab leaves the run alone. Stop targets only
the run owned by this host. Graceful host shutdown stops owned runs; host crash
closes the supervisor control pipe so the companion can clean up owned
processes. On restart, accepted/running receipts become incomplete and include
catalog/driver evidence. The host does not replay their prompts; a person must
submit again with a new request ID. If that explicit submission repeats the
catalog's recoverable prompt, the host uses the shared `prepare_retry` and
`confirm_retry` path; a different prompt starts a new turn.

## Browser workbench

Open the one-time launch URL printed by `leg-web`. The page keeps its launch
token in per-tab session storage and sends no provider credentials. On the
first screen, enter an absolute path or a path such as `~/project` for an
existing folder on the host, or use **Browse…** to walk host directories from
your home folder. The browser shows directory names only; **Use this folder**
fills the workspace path. The same control is available when choosing a
replacement workspace for a recovered conversation. Leg runs tools as the
host OS user with that folder as its working directory; it is not a sandbox.
Provider configuration comes from the environment that launched `leg-web`,
and missing binaries or setup are reported with local recovery steps.

The transcript shows provisional streamed text and tool activity. The
effective provider and model appear from leg's `turn_start` metadata; the UI
does not invent a default. When a [fallback route](../README.md#fallback-routes)
serves the turn, the header, the reply label, and the saved session metadata
name the model that answered. The reply also shows one notice per switch, for
example `Route switched from claude-opus-4-1 to claude-sonnet-4-5
(empty_pool).`, and it stays after a page reload. A terminal turn reply
replaces its provisional text. Stop interrupts the host-owned run. If the
browser reloads or the host connection drops, the page reconnects to a snapshot and event cursor without
resubmitting the prompt. A send whose HTTP response is lost is reconciled with
its saved request ID and prompt hash. If that status check fails, the page
repeats it until the host answers. If the host proves it did not accept the
send, **Retry same send** reuses that ID and exact text; it never creates a new
turn automatically.

If leg cannot start a turn, the page shows the reason and puts your prompt and
its images back in the composer. Fix the problem, then send again. A setting in
the environment that launched `leg-web` needs a restart of `leg-web`; after a
restart, attach the images again. If you typed a new draft before the failure
arrived, the page keeps that draft instead of the earlier prompt. A failed
**Retry turn** also leaves your draft as it is.

Earlier replies keep their document nodes while a later turn streams, so you
can keep a link focused and select or copy history as new text arrives. Each
tab keeps its own composer draft. The transcript shows the submitted prompt
from that tab's pending send or the host snapshot, while the draft stays in the
composer.

Use **Filter by title** in the session rail to narrow the already loaded
session list. The **Search transcript** header button, or Ctrl/Cmd+Shift+F
while the conversation has focus, opens the find bar over the transcript. It
searches the selected snapshot's prompts, replies, failure details, outcomes,
and tool names, inputs, statuses, results, and errors locally. Bash results are
searched as their displayed stdout, stderr, and output-omission text, not the
raw result envelope. Matching ignores whitespace differences, including line
breaks, so a phrase still matches when the output wraps it. The bar shows the
current match and total as `n/m`; its Previous and Next arrow buttons or Enter
and Shift+Enter move through matches. Clear removes the query, and a no-match
message appears when nothing matches. Escape closes and clears the bar, then
returns focus to the search button. Search includes the full transcript text
even when a large tool result is shown as a summary. It does not submit a
request; navigating to a tool match opens its group and details. Searching and
switching sessions leave the composer draft intact.

Tool activity uses compact, keyboard-operable rows. Running calls stay as
individual rows; consecutive calls in a finished turn collapse under a
`N tool calls` row. A call row summarizes its command description or command,
read path and range, or first string input, without exposing the call ID.
Expand a row to inspect its input and output. Bash commands appear as code;
results show stdout followed by non-empty stderr, with omitted bytes noted.
Copy controls are inside the expanded details.

Copy is always an explicit action on a prompt, reply, code block, or tool input,
result, or error. Reply and tool text retain their newlines and Unicode. The UI
briefly reports clipboard success; if clipboard access is denied or unavailable,
it shows selectable text for manual copying. Selecting or viewing transcript
text does not copy it.

The **Download transcript** header button creates a local JSON file with schema
`leg-web.transcript/v1`. Its allowlist is `turn_index`, `prompt`, optional
`reply`, optional `failure_message`, `outcome`, and `tools`. Each tool includes
`tool_name`, `input`, and optional `result` containing `status`, optional
`result`, and optional `error`. The file omits session/catalog identifiers and
names, workspace paths, display metadata, launch tokens, and authorization
headers or keys. Credential-like fields are also removed recursively from
structured tool inputs, including generic token fields and token names using
camel, snake, or kebab case; authorization or auth headers, keys, or tokens;
API, access, refresh, session, bearer, ID, or launch tokens; client secrets and
secret, private, or signing keys; credentials; and passwords. Transcript text
and free-form tool output are kept as recorded. A short-lived status toast
reports the download result. Searching, copying, viewing, and downloading do
not call a provider or execute tools.

For a finished failed or interrupted turn, **Retry turn** explicitly submits
that turn's recorded prompt with the host's next request ID and leaves the
composer draft unchanged. It is disabled while the session is busy or
read-only, or a submission is unresolved. Its title warns that resubmitting may
repeat tool side effects. **Retry same send** is separate:
it appears only when the host proves that a pending submission was not
accepted, then reuses that send's ID and exact text for reconciliation.

Press Enter for a newline. Press Ctrl+Enter or Cmd+Enter to submit. Blank
drafts are ignored, and sends are refused while a turn is running. A draft can
still be edited, and failed prompts remain available. Markdown formatting uses
local DOM rendering: raw HTML is shown as text, unsupported or unsafe links
remain text, and model/tool output cannot load remote images or other resources.

The default theme's tool inspector is opened with its **Show details** button. It shows
the tool name and ID, literal arguments, result or error, and call/result
observation times. The local companion records times for new streamed tool
events; older saved calls without time metadata say **Timestamp unavailable**.
Calls in a running turn are **Pending**. A call with no result in an
interrupted, incomplete, or failed turn is labeled **Interrupted** or
**Missing outcome**. Denied and failed results remain separate, and capped,
incomplete, and catalog warnings remain visible apart from normal success.
Expanding a card only renders the saved display data; it does not contact the
provider.

Assistant replies use the available transcript width; submitted prompts stay
narrower and right-aligned. Soft fades at the transcript edges help clipped
lines read as scrollable content. Long histories use a bounded scrolling window
so the page does not mount every turn or tool detail at once. Focus the
transcript and use Home, End, Page Up, or Page Down to reach any part of the
conversation.
Unmounted turns are not included in the browser's Find search (Ctrl+F); use
transcript navigation to reach older content first. The browser E2E reports
session-selection and inspector feedback through the first animation frame,
plus mounted turn/detail counts and the Chromium version.

Session history browsing and detailed execution inspection are covered by
#85. The manual keyboard and screen-reader checklist is
[`companions/leg-web/tests/keyboard-screen-reader-checklist.md`](../companions/leg-web/tests/keyboard-screen-reader-checklist.md).

## Themes

Production registers only the built-in `default` theme, so the selector is
omitted and the current workbench layout remains the default experience. A
theme is trusted source embedded in the Web binary. Its registry entry has a
stable ID, display name, stylesheet path, and module loader. The host serves
each registered module, template, and stylesheet from an explicit route and
asset allowlist; it does not serve arbitrary files or load themes from a
network or plugin.

The controller owns authentication, session and run state, persistence,
submission IDs, retries, Stop, stream recovery, and transcript safety. A view
mounts its own DOM, binds the shared actions, and renders a read-only model
containing sessions, workspace guidance, transcript/live activity, metadata,
connection and turn state, action availability, and the editable draft. The
view receives no launch token or authenticated transport. Its feature list
controls which optional controls and handlers exist. When tool inspection is
omitted, failed, denied, missing, interrupted, and capped results still have
readable summaries.

The built-in views compose `themes/shared-renderer.js` for common DOM updates,
event binding, and safe transcript rendering. A theme owns that rendering
boundary: it can provide its own template and layout while reusing the shared
renderer. A replacement renderer works from the same model and actions and
must preserve the safe transcript rendering behavior.

When more than one theme is registered, every view includes a keyboard
accessible selector. The selected stable ID is kept in per-tab
`sessionStorage`; unknown and missing IDs choose `default`. Choosing a theme
saves the current session, draft, transcript position, tool expansion, and
pending-send record, then reloads through the existing reconciliation path.
Selection does not submit, retry, or stop a turn. A non-default load or
initialization failure falls back once to `default` with an alert. If `default`
fails, the page shows a startup error and does not retry it in a loop.

To add a source-controlled theme, add its module, HTML template, and scoped
stylesheet under `companions/leg-web/src/assets/themes`, register its ID and
loader in `registry.js`, and add explicit host routes and allowlist entries in
`companions/leg-web/src/lib.rs`. Implement `mount`, `bind(actions)`,
`render(readOnlyModel, actions)`, and `dispose()` using the shared view
contract. `dispose()` releases view-owned global listeners and timers if
startup fails after binding begins. Compose
`shared-renderer.js` when its common presentation fits, or provide a theme
renderer that preserves safe transcript rendering. Keep the production
registry limited to themes intended for release. The alternate fixture is
registered only by the `browser-e2e-themes` Cargo feature.

Run the executable Chromium and Firefox check for the production default,
fixture view, and theme selection/recovery with:

```sh
bash companions/leg-web/tests/theme_browser_e2e.sh
```

## Safari on the same iPhone (#283)

Same-device Safari to a `leg-web` running in iSH is not a viable default on
iOS. This result does not gate the MVP (#279).

Observed on the device: an iPhone 12 (iPhone13,2) on iOS 27.2, with the App
Store iSH 1.3.2 (494) as the host. The run script started `leg-web` in iSH and
copied its printed one-time URL to the clipboard. Pasting that URL into Safari
with *Paste and Go* failed with "Safari cannot open the page because it could
not connect to the server". Back in iSH, the terminal showed a fresh prompt
because iOS had terminated the backgrounded iSH, `leg-web` included.

Prepared on the build host, not on the device: the script served
`leg-0.49.0-i686-unknown-linux-musl.tar.gz` (manifest `leg_version` 0.49.0,
SHA-256 `8709e97d212e707a10a38f20756171fe3583a8af109b1a9fa69957de22ddc975`).
`scripts/release.sh verify-ish-archive` and the inner
`sha256sum --check SHA256SUMS` passed there. The script was set to launch:

```sh
leg-web --no-open --bind 127.0.0.1:13583 --state-dir ~/leg283/state-a \
  --leg-bin ~/leg283/b/leg --supervisor-bin ~/leg283/b/leg-ui-supervisor
```

Not captured on the device: iSH was terminated before the run log was sent, so
the archive version and SHA-256, the checksum result, the bind and port, and
the listener state are unrecorded. The remaining cases were never performed:
the bare `127.0.0.1` and `localhost` entries, background and relaunch, the port
collision, and the non-loopback bind. The package tests (see Validation) cover
loopback binding, the `--bind` collision hint, non-loopback rejection, and the
Host check, outside the device. A retry using iSH's location keep-alive
(`cat /dev/location`) was cancelled, because a product cannot require that
permission and the retry would not change the conclusion. No further phone run
is needed, and the phone was released to xps #310. The run makes no LAN or
cross-device claim.

LegHost today embeds iSH and renders its terminal in a `WKWebView`. It ships
the `ios-mobile` bundle, which has no `leg-web`, and reads its pinned inputs
from the app bundle, so the generic archive cannot be injected on the device.
The same provisioner on the build host rejects the generic archive. Against the
current pins it fails with `leg_guest_bundle has the digest 8709e97d…, expected
04cb0ff1…`. Under `ios-mobile` pins carrying the generic digest it fails with
`the guest bundle contains an unexpected file: leg-web`. The `generic-bundle`
fixture in `ios/tests/guest_provision_test.c` asserts the same rejection.

`leg-web` therefore stays only in the generic iSH artifact. The mobile follow-up
belongs to LegHost and needs its own ticket. LegHost would ship `leg-web` in its
own pinned bundle and open the UI in an in-app `WKWebView`. The server and the
page would then run in one foreground app, with no separate iSH, no Safari, and
no background termination.

## Validation

Run the host package tests with:

```sh
cargo test --locked --manifest-path companions/Cargo.toml -p leg-web
cargo build --locked --bin leg
cargo build --locked --manifest-path companions/Cargo.toml -p leg-ui-client --bin leg-ui-supervisor
cargo build --locked --manifest-path companions/Cargo.toml -p leg-web
python3 companions/leg-web/tests/lifecycle_smoke.py \
  companions/target/debug/leg-web \
  target/debug/leg \
  companions/target/debug/leg-ui-supervisor
python3 -m pip install --requirement companions/leg-web/tests/browser-requirements.txt
python3 -m playwright install chromium firefox
python3 companions/leg-web/tests/browser_e2e.py --browser chromium \
  companions/target/debug/leg-web \
  target/debug/leg \
  companions/target/debug/leg-ui-supervisor
python3 companions/leg-web/tests/browser_e2e.py --browser firefox \
  companions/target/debug/leg-web \
  target/debug/leg \
  companions/target/debug/leg-ui-supervisor
```

Package tests cover loopback binding, host ownership, authentication and
same-origin checks, malformed input, unknown IDs, traversal attempts, token
bootstrap, durable receipt/high-water boundaries, and event cursor recovery.
The fake-provider lifecycle smoke covers a lost submit response and duplicate
request, two tabs, disconnect/reconnect, expired cursors, an incomplete
provider stream, Stop, host crash cleanup, graceful shutdown, and restart
without prompt replay. CI runs these checks on Linux and macOS; Windows runs
the Web package tests and builds the host binary. The Chromium browser E2E
covers exact multiline input and one-submission counts across IME, Enter,
repeated clicks, network and provider retries, and refresh; live tool activity
and Stop; startup failures that return the prompt, its image, and the reason;
safe Markdown output; large tool summaries; history scroll anchoring;
and the required viewport sizes. Browser E2E runs with the Playwright-pinned
Chromium and Firefox builds on Linux; CI also runs the native host checks on
Linux and macOS. Its unauthenticated and hostile-origin POST attempts must be
rejected without changing the session request ID or reaching the fixture.
