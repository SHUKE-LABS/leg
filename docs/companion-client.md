# Companion client contract

`leg-ui-client` is the shared subprocess driver for human companion programs.
It lives in the independent `companions` Cargo workspace; the root `leg`
package does not depend on it and is not a workspace member. Build and test it
with:

```sh
cargo test --locked --manifest-path companions/Cargo.toml -p leg-ui-client
```

Companion executables install `leg-ui-supervisor` beside themselves and call
the library API:

```rust,ignore
let client = leg_ui_client::Client::new(leg_ui_client::ClientConfig::default());
let mut turn = client.start(TurnRequest::new(
    prompt,
    working_directory,
    LegSession::Existing(session_id),
))?;
while let Some(event) = turn.observe()? {
    // Render validated live text and tool events.
}
let outcome = turn.wait()?;
```

An event loop that reads `CatalogTurn` on a worker thread can retain a cloneable
`turn.stop_handle()` and request Stop from its input thread while the worker
continues draining stream events.

`start` accepts one whole prompt for one session. The prompt is sent as UTF-8 on
stdin and stdin is closed before provider work begins. The native executable is
run directly, with an explicit working directory and canonical
`LEG_SESSION_DIR`; no shell or launcher process owns the turn. Provider
configuration and `LEG_PRETOOL_HOOK` are inherited by leg. The companion does
not resolve credentials, retry requests, rehydrate history, run tools, or write
authoritative trails.

Lifecycle hooks use the same runtime as CLI turns. `LEG_HOOKS_CONFIG`, when
set, selects the configuration file; otherwise leg checks `.leg/hooks.json` in
the selected workspace, then the per-user file. For example:

```json
{
  "version": 1,
  "hooks": [
    { "id": "audit-turn", "event": "TurnStart", "command": "hooks/audit-turn" }
  ]
}
```

Each hook receives a JSON payload on stdin. A turn hook includes
`hook_event_name`, `cwd`, `prompt`, and, for a session turn, `session_id` and
`turn_index`; tool hooks also receive their name and input or result. A
`PreToolUse` denial becomes a model-visible tool error and denied trail record.
Failures in other hooks are reported to stderr and do not change the turn
result. Hooks have a fixed 30-second timeout. Project hooks are trusted
executables and run with the operating-system permissions of the user running
leg; the companion does not sandbox them. See [Hooks v1](hooks-v1.md) for the
event payloads, ordering, configuration precedence, and failure details.

## Shared session catalog

TUI and Web use `SessionCatalog` from the same companion package. The catalog
stores names, the selected canonical working directory, timestamps, display
metadata, and separate per-interface drafts. It never stores process
environment values or provider credentials.

The default state root is `$XDG_STATE_HOME/leg-ui` on Linux, falling back to
`~/.local/state/leg-ui`; on macOS it is
`~/Library/Application Support/leg-ui`. Windows uses
`%LOCALAPPDATA%/leg-ui`. Set `LEG_UI_STATE_DIR` or
`SessionCatalogConfig::state_dir` to choose another root. Metadata is kept in
`catalog.json`; leg-owned JSONL trails are kept in `sessions/`.
Catalog-managed turns always pass that `sessions/` directory as
`LEG_SESSION_DIR`, even if the launching process inherited another value.
The lower-level `Client` API retains its standalone session-store resolution.

Opening or browsing the catalog reads trails without running leg or executing
tools. The browser pairs tool calls with their results and represents successful,
failed, interrupted, and incomplete turns. A compatible future event is
ignored while known history is kept. Missing or malformed trails produce
warnings and read-only entries. A trail without catalog metadata is shown as a
recovered, read-only session until a person selects an existing workspace; the
catalog never derives a workspace from tool output. If a saved workspace
disappears, submission stays blocked until a replacement is selected.

A session may also record an ordered list of additional directories. Each is
canonical, an accessible directory, and distinct from the primary workspace and
earlier entries; legacy records load with none. The primary workspace stays
the process and tool working directory. A turn copies the list under the catalog
lock before it starts, and the supervisor sends it to leg in the input envelope
as `workspace_context: {"directories":[primary, additional...]}` with the prompt
`body` unchanged. Leg adds that object to the turn's system prompt as one
`Workspace context (non-user):` block; it is not user text and is not written to
the trail. The field is omitted when there are no additional directories.
Adding a directory during a turn affects only later turns.

Catalog updates use a cross-process lock and atomic file replacement. Starting
a new session writes a tokenized pending attempt with the controller's process
birth identity and a candidate session ID, then releases the catalog lock
before startup. The supervisor records its own process identity before it may
launch leg. Once the managed trail exists, it writes a token-matched handoff
for that exact session before the controller binds the draft at `turn_start`.
Reopening or reading the catalog reconciles unfinished attempts from those
records, process identities, the session lock, and the trail; it never starts
leg or calls a provider. It binds a completed attempt only when the handoff and
trail match and all owners and locks are gone. A live or ambiguous attempt
stays pending with an actionable warning. Stale handoff, failure, and recovery
updates cannot change a newer attempt.

Reopening or importing a session only reads its trail. Starting another
prompt and retrying a failed or incomplete prompt are explicit operations.
Retry keeps the original prompt and returns the shared warning
`Retry sends this prompt again and may repeat tool side effects.` The
supervisor's session lock is held until owned leg and tool processes finish;
catalog workspace changes and retries require that lock to be idle.
Display status inspects an existing primary lock while holding its short-lived
coordination sidecar, named by appending `.coord` to the primary `.lock` path.
A missing primary lock means idle and creates neither that primary lock nor a
coordination sidecar. Supervisors use the same sidecar only while inspecting or
initially acquiring the primary lock, then release it immediately; waiting for
session creation happens outside it. The sidecar coordinates inspection, while
only the persistent primary session lock represents ownership through leg and
tool cleanup.

Use `SessionCatalog::export_transcript` to export the parsed leg trail. It
contains trail events only, without catalog metadata or inherited environment
values. Failed and incomplete turns are displayed but are not included in
resumed provider history; leg reconstructs history from complete successful
turns in its own trail.

Drafts may hold ordered text and image blocks. `stage_draft_image` checks the
JPEG, PNG, GIF, or WebP magic bytes, any declared MIME, and the base64-encoded
limits (10 MB per image, 32 MB per turn) before it writes private bytes under
`draft-attachments/`. Draft records keep only an opaque ref, MIME, byte size,
SHA-256, and a basename or `clipboard image` label. `start_draft_turn` copies
the images into the session's private staging directory and sends opaque refs;
leg reads the bytes, records them in its trail, and removes the copies when
the turn ends. `claim_submission` records a request identity with the ordered
text and SHA-256 fingerprint: the same identity with the same draft replays
without a second start, and with changed text or images it conflicts. After a
reconnect, `resolve_submission` reports the send as pending, accepted (with its
turn and outcome), or not accepted. Staged bytes no draft or pending send
references are deleted; unsent draft images expire after seven days, and a
catalog reopen sweeps orphans, stale staging, and images of deleted sessions.
Retrying a recorded image turn restages the same image from the trail.

For example, a host UI creates a draft and submits it explicitly:

```rust,ignore
let catalog = SessionCatalog::open(SessionCatalogConfig::default())?;
let draft = catalog.create_draft(
    SessionInterface::Tui,
    Some("Build session".into()),
    Some(&working_directory),
)?;
let mut turn = catalog.start_new(&draft.id, SessionInterface::Tui, prompt)?;
while let Some(event) = turn.observe()? {
    // Render validated events; turn_start binds the leg session id to the draft.
}
let outcome = turn.wait()?;
```

## Binary selection

`npm i -g @shukelabs/leg` provides `leg`, `leg-tui`, and `leg-web`. The UI
launchers run native binaries from the matching platform package, which also
contains `leg-ui-supervisor` beside them. The helper is selected automatically;
no `LEG_UI_SUPERVISOR_BIN` setting is needed.

The default resolver finds `leg` on `PATH`. A host UI may set
`ClientConfig::leg_bin` for its `--leg-bin` option. Direct native source/archive
installations are used as-is. The published `@shukelabs/leg` npm launcher is
recognized by its exported platform resolver and is resolved through Node to
the installed platform package's native `leg` executable. Symlinked global
PATH entries are canonicalized before recognition.

On Windows the lookup enumerates the executable extensions from `PATHEXT`, so
`leg.exe` and `node.exe` are found, and it tells a native binary, the
published npm launcher, and a script wrapper apart. A package-manager shim
that comes first on `PATH` is stepped over: the search continues until it
reaches a native binary or the launcher. An explicit `--leg-bin` path keeps its
fail-fast check, and a script wrapper is rejected with instructions to select
a native binary. A generated npm or pnpm shim is never a valid `--leg-bin`
value, because the companion has to start the native binary itself.

`leg install` puts the four native binaries in a per-user directory that this
resolution finds: `%LOCALAPPDATA%\leg\bin` on Windows, and `$XDG_BIN_HOME` or
`$HOME/.local/bin` on Unix. See the [README](../README.md#install-the-native-binaries).

Before a turn, the client runs the resolved executable's `--version` and
`--help`, with credentials removed, and requires the `--stream-json` capability.
Missing binaries, npm platform packages, Node.js, or stream support produce
recoverable setup errors before a paid request. The private helper can be
installed beside the UI binary or selected with `LEG_UI_SUPERVISOR_BIN`.

## Skills in companion turns

The supervisor launches the native binary in the selected workspace with the
same stream entry point for every companion turn:

```text
leg exchange --stream-json --new-session-id <reserved-session-id>
leg exchange --stream-json --session <session-id>
```

The first command creates a session and the second resumes it. The supervisor
sends the prompt on stdin and keeps provider output on the JSON event stream;
Leg performs Skill discovery and activation inside that turn.

For example, a workspace can contain
`.agents/skills/release-notes/SKILL.md`:

```markdown
---
name: release-notes
description: Draft concise release notes from a change list.
---
Group changes by user-visible effect. Call out breaking changes separately.
```

Start a companion turn with a prompt such as `Use the release-notes Skill to
summarize these changes: ...`. Leg discovers metadata from project Skill roots
and the configured user roots described in the [Skills v1 contract](skills-v1.md).
The provider sees that catalog first and loads the body only after an explicit
`activate_skill(snapshot_id, name)` call. A new or resumed turn gets a fresh
catalog; activation and resources do not carry over. Precedence is configured
`LEG_SYSTEM_PROMPT`, project `AGENTS.md`, the caller's request, then activated
Skill instructions and resources. Those bodies and resources stay out of
session history and trail records. The catalog summary and activation status
are visible on stderr; tool calls and acknowledgements are recorded in the
session trail without the loaded content.

## Ownership and outcomes

The companion supervisor holds a kernel-released exclusive lock in the
canonical session store until both leg and its tools have exited. Existing
sessions acquire only their per-session lock, so they can start while an
unrelated new session is still binding. New-session creation reserves a
native `sess-...` candidate ID. The supervisor acquires that ID's session lock
before launching leg; a short store creation guard serializes startup until
the token-matched trail handoff is durable. Leg creates the trail with
exclusive file creation, so a preexisting trail is never
overwritten. Different sessions can run concurrently. A competing start
returns `StartError::Busy` without invoking a provider.

Older pending drafts may have no attempt identity or session association. They
remain `Unknown`; recovery preserves both the draft and any orphan trail and
does not resend the prompt. Before copying one into a new conversation, stop
the companion that owned it, wait for its supervisor and native `leg` process
to finish cleanup, and confirm those processes have exited in the operating
system's process viewer. If ownership cannot be confirmed, leave the draft
pending and do not submit it again.

To preserve a legacy draft, keep its Web tab open, copy the composer text and
the `Workspace:` path, then choose **New conversation**, enter that same
workspace, and paste the text into the new composer. The old draft and any
orphan trail remain in the catalog. Web keeps unsent composer text in that
tab's session storage. If the text was saved in catalog metadata by an
interface such as the TUI, print pending drafts with no session handoff from
`catalog.json` under the state root described above. Set `CATALOG` to that
file's full path:

```sh
python3 - "$CATALOG" <<'PY'
import json, sys

with open(sys.argv[1], encoding="utf-8") as catalog_file:
    sessions = json.load(catalog_file)["sessions"]
for draft_id, record in sorted(sessions.items()):
    attempt = record.get("pending_attempt") or {}
    if not record.get("pending_new_turn") or attempt.get("native_session_id"):
        continue
    print(f"draft: {draft_id}; name: {record.get('name') or ''}")
    print("workspace:", record.get("cwd") or "")
    for interface, text in sorted(record.get("drafts", {}).items()):
        print(f"\n[{interface} draft]\n{text}")
PY
```

Use the printed workspace and desired interface draft when creating the new
conversation. Keep the old catalog entry and trail so the original attempt's
history is not lost. If the composer text is no longer in the Web tab or in
catalog metadata, it cannot be recovered from the trail; the trail remains
preserved for inspection.

The supervisor is a separate process. Dropping a view does not drop the
controller's turn handle; dropping the controller handle closes its control
pipe, and controller process death does the same. The supervisor then sends
SIGINT to the owned leg process, lets leg clean up its active bash group for up
to two seconds, and only then force-kills observed owned descendants after
checking each process's start identity and process group. The session lock
stays held until cleanup finishes. Forced termination yields
`TurnOutcome::Incomplete { forced: true, .. }`.

`observe` validates `leg.exchange.stream/v1`, zero-based sequence order, event
fields, and request/response correlation. Unknown event names in this schema
are surfaced as `StreamEvent::Unknown`; an unsupported schema or malformed
record is a protocol error. The terminal response is authoritative; deltas
are provisional. `wait` returns success only for a correlated response with a
zero leg exit status; its `capped` flag carries the core tool-round warning for
the UI to display. The wrapped response also carries the provider's
`stop_reason`, including `max_tokens`, so a UI can distinguish a truncated
answer. Provider/error responses remain failures, interrupted turns are
`Stopped`, and EOF without `turn_end`, malformed framing, or an exit/outcome
disagreement is incomplete. The client never retries or replays the prompt.
Provider credentials are never included in client metadata, and stderr/error
diagnostics redact inherited credential values, including every credential in
`LEG_FALLBACK_ROUTES`. If that variable is not valid JSON, its whole value is
redacted. The key in the per-user `provider.json` is redacted too, and a key
replaced while the UI runs stays redacted.

CI runs the companion suite on native Linux and macOS hosts. Its Stop and
abrupt-controller cleanup tests check for an interrupted session trail and
process disappearance on both platforms. A native Windows ConPTY lane checks
the TUI Stop path against the owned tool process tree.

The native Windows build 26300 ConPTY behavior run passed, including
`stop_owned_tool_process_tree`. The harness drives ConPTY directly through
pywinpty and does not cover Windows Terminal frontend behavior.

Companion dependencies remain in `companions/Cargo.lock`; verify the core
graph with:

```sh
cargo metadata --locked --manifest-path Cargo.toml
```

## Experimental Web host

The authenticated loopback browser host and #84 first-session workbench are
documented in [leg-web.md](leg-web.md), including its launch token, API and
snapshot contract, retention limits, browser controls, accessibility checklist,
startup options, and fake-provider/browser validation. Session history browsing
and execution inspection remain #85.

## Experimental terminal UI

After `npm i -g @shukelabs/leg`, run `leg-tui` in a terminal.
For a source build, build the native `leg` binary and the companion supervisor,
then launch the UI with their native binary paths:

```sh
cargo build --locked --bin leg
cargo build --locked --manifest-path companions/Cargo.toml -p leg-ui-client --bin leg-ui-supervisor
cargo run --locked --manifest-path companions/Cargo.toml -p leg-tui -- \
  --leg-bin "$PWD/target/debug/leg" \
  --supervisor-bin "$PWD/companions/target/debug/leg-ui-supervisor"
```

The UI inherits provider configuration from its launching environment. If that
names none, leg uses the per-user
[provider file](../README.md#provider-file). With only an OpenAI key, choose
OpenAI (`openai-responses`), whose default model is `gpt-6.2-sol`; Another
server (`openai-chat-completions`) needs a model name. The UI
requires terminals on both stdin and stdout; `leg-tui --help` and `--version` work with
redirected streams. New sessions use the canonical directory leg-tui was
started from as their workspace. On first use, it opens a draft there and shows
the warning and the workspace, then the composer; Esc on the warning chooses
another workspace for that draft, and Esc on the workspace screen goes back to
the warning with the folder that was recorded. F1 or `?` lists the keys. If the
launch directory cannot be resolved, the TUI shows the error, creates no
session, and asks for a workspace path. Later starts open the session picker
when a session has a turn, a draft with text or an image, or an active run of
its own; otherwise the start goes on with the empty draft of the launch folder
that has no name and no model of its own, and makes one when there is none.
Reopened sessions keep
their recorded workspace, and N creates a session in the launch directory. The
first-run warning reads exactly:

> Leg can run shell commands and modify files as your OS user. The workspace is its working directory, not a sandbox.

When another interface has already populated the catalog, the TUI still shows
the warning before starting its first new session or sending a prompt. Enter
records the acknowledgement in the catalog for later TUI sessions.

When a send cannot start a turn, for example because no credential is set, the
whole reason is shown at the end of the conversation until the next send, and
the draft is kept. PageUp and PageDown reach a reason longer than the screen.

The minimum terminal size is 48 columns by 24 rows, or 80 columns by 22 rows.
Below that size the UI asks you to resize and names the size that is needed
there; it keeps the draft and active turn, and ignores every key except Ctrl-C
until the terminal is large enough again, so the screen under the notice does
not change. `NO_COLOR` and `TERM=dumb` disable color while
text labels continue to identify every status.

The TUI redraws for visible changes and coalesces stream updates to no more than
one frame every 34 ms. It processes at most 64 queued turn messages per event
loop cycle. A due repaint may wait one extra batch after a full batch, then draws
even if the next batch is full, so sustained streams cannot suppress redraws.
Elapsed-time redraws run only while a turn is active. Rendered transcript rows
are cached by turn revision, terminal width, and color policy, so unchanged turns
are not reparsed or wrapped again. Deterministic tests track draw and message
counts, rebuilt turns, and generated rows, including a simulated idle interval
and dual-session stream. Run them with:

```sh
cargo test --locked --manifest-path companions/Cargo.toml -p leg-tui
```

The empty conversation offers three example requests. The empty composer
says `Ask leg to do anything` and shows `/ commands · @ files · ? keys`.
These hints disappear as you type. The draft grows from one to four content
rows as it wraps. The conversation uses the remaining space.

The line below the composer shows the model, estimated context left and
workspace folder, with `+N` for additional directories. Before the first
turn it shows the configured model or the provider's default model name.
A provider without either shows `model not set`. A fresh conversation starts
at 100%. After a successful turn, leg subtracts the final provider call's
input and output tokens from the serving route's window. The result estimates
room left before the next request adds instructions or compacts history.
The estimate is unknown for restored history, while waiting for new usage,
after a failure, stop or model change, or when the provider or an older leg
omits the figures.

The session rail is hidden below 105 columns; at
wider sizes F8 toggles it, while F3 always opens the full session picker. The
inspector docks only when it leaves at least 60 columns for the conversation
and 36 for details; otherwise it opens as an Esc-dismissible overlay. Long
header values are elided to fit, and the session picker retains complete
titles and workspace paths plus the current model when known.

Below 80 columns the TUI uses one column. Notices wrap to at most three
rows above the status line. Dialogs and the
command palette fill the terminal, and the inspector covers everything above the
composer. The session picker shows details only for the selected session, and a
long title leaves room for its state and age. Text that does not fit ends in
`…`. A long query or path being typed starts with `…` instead, so its end stays
visible. Key hints are never shortened.

Enter sends a nonblank prompt. Alt-Enter and Ctrl-J insert a newline at the
editor cursor. Ctrl-S has no action. Left/Right move by grapheme, Home/End move
within the current line, and Backspace/Delete remove a grapheme.

Up/Down move between the rows of a draft and keep the column where the row is
long enough. In an empty composer, Up shows the last prompt of this
conversation, also after the conversation was reopened. Up and Down then go on
through the prompts, and Down after the newest one leaves the composer empty.
After the cursor was moved inside such a prompt, they move between its rows
first. Repeated prompts count once, and images do not come back with the text. A
draft that was edited is never replaced.

Ctrl-Z undoes and Ctrl-Y redoes; a bracketed paste is one edit, preserves
Unicode and line breaks, normalizes CRLF/CR to LF, and discards other control
characters.

F1, or `?` typed into an empty composer, opens the full keyboard guide; the same
key or Esc closes it. In a draft with text, or pasted, `?` is prompt text. F2
and Ctrl-P open the same searchable command palette; type to filter action
labels case-insensitively, use Up/Down to select, Enter to invoke an enabled
action, and Esc to return to the unchanged composer draft and cursor. Palette
typing and paste stay out of the prompt.

Esc closes what is open: the guide, the palette, a list, or the inspector. With
nothing open it stops the viewed active turn and never exits; the footer says so
while it applies. Ctrl-C also first stops the viewed active turn. If the viewed
session is idle while background turns are active, Ctrl-C opens a named Stop
chooser; Escape cancels, and Enter stops only the selected run while it remains
active. If no TUI turns are active, Ctrl-C saves drafts and exits. An active
turn owned by another interface disables Exit so it cannot be abandoned
silently. External SIGINT and SIGTERM use the shared turn controller to stop an
active turn, wait for process cleanup, save the draft, and restore the terminal.
Editing stays available during a turn, but another Enter is rejected while busy.

Typing `/` in an empty composer opens the command list above it. More letters
filter it, Up/Down choose, Tab completes the name, Enter runs the command, and
Esc closes the list and keeps the text. Pasted text never opens it.

| Command | What it does |
| --- | --- |
| `/new` or `/clear` | Starts a new session |
| `/resume` | Opens the session list |
| `/rename` | Renames this session |
| `/model [name]` | Shows the model, or sets it for this session |
| `/status` | Shows provider, model, session id, folder and added folders |
| `/copy` | Copies the last answer |
| `/export` | Exports the transcript |
| `/settings` | Opens the provider settings |
| `/add-dir <path>` | Adds a folder to the session |
| `/help` | Shows the keys |
| `/quit` or `/exit` | Saves drafts and exits |

A one-line draft is a command when its first word is `/` and lowercase letters
or `-`, alone or before a space. Commands run in the TUI and are never sent. An
unknown command, a command with text it does not take, and one that cannot run
now stay in the composer, and the footer says why. Everything else is a prompt:
`/tmp/x.md`, `/home/a do this`, and any text with a line break.

The commands do what the palette entry of the same purpose does, also while a
turn runs: `/rename` and `/quit` then give the palette's reason. `/copy` takes
the latest finished turn that has an answer and copies it as F5 does; F7 saves
it to a file. Before the first turn, `/status` shows the provider and model of
the environment or the provider file, when they name one.

`/model <name>` sets the model of this session from the next turn on, also while
a turn runs. The choice is stored with the session, so it is still there after a
restart, and turns that leg-web starts in the session use it too. It wins over
`LEG_MODEL` and the provider file; other sessions do not change. `/model default`
removes the choice. `/model` alone shows the model, where it comes from, and
these two forms. leg cannot list the models a key may use: a wrong name fails the
next turn with the provider's error and the advice to use `/model`.

Typing `@` at the start of the draft or after white space opens a list of the
workspace files above the composer. More letters filter it by any part of the
path, in any case; names that start with them come first. Up/Down choose, Tab or
Enter puts the path in the draft, and Esc closes the list and keeps the text.
The path is written as `@src/main.rs`, relative to the workspace, or as
`@"a b/c.txt"` when it has white space. The prompt is sent as written; the model
reads the file with its own tool. Pasted text and `a@b.c` do not open the list.
When no file matches, the list says so and Enter sends the prompt.

In a git work tree the list has the tracked files and the new ones that are not
ignored. Elsewhere, or without git, it has every file outside hidden folders;
linked folders are not entered. Names with control characters or invalid UTF-8
are left out. Each `@` reads the files again on a thread of its own. Until that
ends the list says that it is not complete, and Enter does nothing. It holds at
most 20,000 files and says so when there are more.

Sending a draft of exactly `/add-dir <path>` adds a directory to the session's
workspace context instead of sending a prompt. A relative path starts at the
primary workspace and keeps interior spaces; there is no shell expansion. On
success, or when the directory is already the primary or an added directory,
the draft is cleared and the status names the canonical path. A missing,
non-directory, inaccessible, empty, or multi-line path leaves the draft and
the session unchanged. `/add-dir` works while a turn is running and applies to
later turns. Added directories cannot be removed from the TUI.

Palette actions add images to the draft at the cursor. **Attach image file**
asks for a path; **Paste image from clipboard** reads the host clipboard
through PowerShell on Windows, `osascript` on macOS, or `wl-paste`/`xclip` on
Linux. Without a supported clipboard tool, the status says to attach a local
file instead or use Web/iOS. A bracketed paste stays text, except the image
notice of the [iOS host](../ios/README.md#image-attachments) when it set
`LEG_HOST_ATTACHMENT_DIR`. The composer
shows each image as `[image N]`, and a panel above it lists the filename or
`clipboard image`, MIME, and size. **Remove draft image** opens a chooser;
Enter or Delete removes the selected image. Invalid bytes, a MIME mismatch,
size overflow, an unreadable file, or a cancelled paste is rejected before
anything is staged, with a status that names only the basename. Image edits
reset undo history. A prompt still needs text.

Each send keeps one request identity while the draft is unchanged. Reopening a
session after the TUI exits mid-send reconciles that identity with the trail.
A recorded success clears the draft. An unrecorded send keeps the draft for an
explicit resend. Removing an image changes the draft, so the next Enter is a
new send. When the provider or model rejects images, the turn fails as
`image_input_unsupported`, naming the provider and model. That failure is not
retryable. The draft keeps its images; set an image-capable model with `/model`
or remove the image, then send again. The failed turn in the
conversation gives this advice in full; after a rejected key it names Provider
settings (F2). Images are never stripped or resent automatically. Transcript
rows show `[image: MIME · size]`; no image bytes or local paths reach PTY input,
supervisor records, events, or diagnostics.

The TUI image fixtures use an injected clipboard. On Linux and macOS, the
controller contract also sends an ordered text/image/text turn and an
unsupported-image 4xx to the fake provider. Run both with:

```sh
cargo test --locked --manifest-path companions/Cargo.toml -p leg-ui-client
cargo test --locked --manifest-path companions/Cargo.toml -p leg-tui
```

F3 opens the session picker. It shows each title, workspace, recent activity,
turn count, and state. Use `/` to filter titles, Up/Down to select, Enter to
reopen, N to create, R to rename, W to replace a missing workspace, and S to
search. A session with added directories shows `+N dirs` after its
workspace, and the selected session lists them in order on an `also:` line,
marking any that no longer exist as `(missing)`. Opening such a session reports
the missing directory without blocking sends or replacing the primary
workspace; restore it or add a replacement with `/add-dir`. Busy, recovered,
read-only, missing-workspace, and unverified ownership
states are labeled in the picker and have an actionable status when opened.
Reopening only reads history; it does not send a request. Each open session keeps
its own composer draft and scroll position. An active turn continues in the
background while another session is viewed. The footer and picker name each
background session and show its text state. Returning to it does not submit the
prompt again.

Ctrl-F searches session titles and the complete sanitized transcript source,
including assistant text and full tool inputs/results outside the viewport or
compact tool row. Up/Down moves between matches. Enter opens the matching session
at the source row; a tool input/output match also opens that exact call's details.
Ctrl-U clears the query, and Esc closes search. Ctrl-Up/Down focuses the previous
or next tool row without editing the composer. F4 opens that call's inspector;
Escape closes it and returns to the same focused row. With no focused tool row,
F4 keeps its per-turn inspector behavior. Inspector Up/Down selects fields; `[` and
`]` select a neighboring turn. Long inspector fields can be read with
Shift-PageUp/Down.

Each tool call occupies one elided row at the terminal width, with its text state.
Rows show the path for `read`, `write`, and `edit`, with `read` offset/limit when
supplied. Bash rows show its description or command; unknown tools show their
name and first string input when available. Call IDs stay in details, where they
pair same-name calls with their own results. Pending, running, completed, failed,
denied, interrupted, and missing-result states stay distinct. A completed bash
command with a nonzero decoded exit code shows `exit N`; a timeout is labeled as
timed out.

The inspector shows the complete sanitized input. Bash JSON result envelopes,
including the core's JSON-string form, show stdout and stderr separately with
their exit code, status, and supplied omitted-byte counts. The full literal bash
result remains available as its own field; malformed or unknown envelopes fall
back to literal output. Read output stays literal. Supplied edit diffs receive
addition, removal, and context styling and retain their truncation marker. No
diff is created for write or missing patch data. All details use the same
terminal-control sanitation as the transcript. A failed, interrupted, or
incomplete turn is never replayed by viewing it.

F5 requests a terminal OSC 52 copy of the selected inspector field, including
readable bash output fields or the full literal input/result; copying is explicit
and never executes the text. If the terminal blocks clipboard access, F7 saves
the selected field to a file. F6 exports transcript data only, without catalog
metadata or inherited keys, and asks before replacing an existing file.
The command palette lists session browsing/switching, new conversation, rename,
workspace selection/replacement, search, inspect, copy/save, export, retry,
rail visibility, Stop, help, and Exit. Unavailable actions remain visible with
their reason. State is refreshed when an action is invoked, so a completed run
or a new owner cannot make a stale Stop or retry act on a different operation.
Notices and named background activity appear above the status line.
F1 opens the complete keyboard guide.
Ctrl-R in the inspector and palette retry offer an explicit retry only for the
latest failed, interrupted, or incomplete turn. Confirm with Y after reading
`Retry sends this prompt again and may repeat tool side effects.` Press N or Esc
to cancel; Enter also cancels without resending.

The conversation has no frame or numbered turn headings. A successful answer
ends with its text. Failed and stopped turns keep a short status line.
Prompts, replies, tools, errors and warnings remain distinct without color.
Assistant headings, lists, inline code, and fenced code receive lightweight
Markdown styling. Code content and indentation stay literal. Unsupported or
malformed inline syntax stays readable as source, and an unfinished streamed
fence shows its content as code. Inspector copy/save and transcript export keep
the sanitized source and original line breaks; Markdown formatting and visual
wrapping are only for the reader.

The header shows the turn state and session title. A second row appears
for a catalog problem, a running clock or an active tool. States include Idle,
Starting, Running, Stopping, Succeeded, Failed, Interrupted, Incomplete, Capped,
or `Succeeded (truncated)` as text, including when color is disabled. A missing
terminal outcome is incomplete; forced cleanup is labeled separately from a
graceful interruption. When a fallback route serves the turn, the status line names
the model that answered, and a `Notice:` row below the prompt names both models
and the reason for the switch. Streamed text is grouped by round and block, then
reconciled with the authoritative terminal response so earlier tool rounds stay visible once.
Tool summaries are bounded to one row, while full output remains navigable in the
inspector. The TUI removes whole ANSI, CSI, and OSC sequences, including
sequences split across stream deltas, from provider text, tool data, errors, and
stderr.

PageUp and PageDown move by visible transcript rows; Ctrl-End follows the newest
text. A scrollable history shows `Rows a-b of N` above the conversation.
The viewport anchors each row to its source message/block and byte offset,
so new stream chunks and response reconciliation keep the same reading position
and show a new-content indication. Resize keeps that source position as wrapping
changes. Search jumps into the matching block, and long unbroken text wraps
without splitting graphemes. Sending clears the editor for a new draft. On
failure, interruption, or incomplete cleanup, the submitted prompt returns only
when the editor has not changed; a newer editable draft is kept. Enter on the
unchanged failed prompt opens an explicit retry confirmation with `Retry sends
this prompt again and may repeat tool side effects.` Only Y retries; Enter, N,
and Esc cancel without resending.

Focused Rust rendering/navigation checks use a generated 10,000-line answer
with a long unbroken Chinese and emoji line. The native Linux/macOS PTY smoke
test uses the local fake provider and explicit binary paths. It covers 48x24,
80x24, and 120x40 layouts, responsive rail and inspector, resize recovery, signal cleanup,
non-TTY startup, color-disabled output, session creation/rename/reopen after
restart, the command list and an unknown command,
palette filtering/cancellation/availability and stale-action races,
model and context status, command-palette captures at 48x24, 80x24, and 120x40,
history search and inspection, cross-interface busy rejection, named
background Stop selection, draft and scroll retention, copy/export
confirmation, a 1,000-turn history, composer and active-turn workflows, and the
delayed Stop regression. The history test reports open and inspector response
times without gating them; the 200 ms release gate is in
`responsiveness_harness.py`. Catalog loading is measured separately. It uses
the pinned Python VT parser in `companions/leg-tui/tests/requirements.txt`;
install that test-only dependency in a virtual environment before running it:

```sh
venv="${TMPDIR:-/tmp}/leg-pty-test-venv"
python3 -m venv "${venv}"
"${venv}/bin/python" -m pip install --requirement companions/leg-tui/tests/requirements.txt
cargo build --locked --bin leg
cargo build --locked --manifest-path companions/Cargo.toml -p leg-ui-client --bin leg-ui-supervisor
cargo build --locked --manifest-path companions/Cargo.toml -p leg-tui
cargo build --locked --manifest-path companions/Cargo.toml -p leg-web
"${venv}/bin/python" companions/leg-tui/tests/pty_smoke.py \
  --tui-bin companions/target/debug/leg-tui \
  --leg-bin target/debug/leg \
  --supervisor-bin companions/target/debug/leg-ui-supervisor \
  --web-bin companions/target/debug/leg-web
```

The focused `--tool-summary-only` PTY check covers same-name call pairing,
decoded and nonzero bash results, truncation and literal fallbacks, edit diff,
denial, missing results, unknown tools, search, copy/save, and the Escape return
to a focused row. Its 48x24, 80x24, and 120x40 views are recorded in
`companions/leg-tui/tests/captures/` as `tool-summary-<size>.txt`.

The `--slow-first-chunk-only` mode reruns the background session check against a
fake provider that delays its first streamed chunk (`--first-chunk-delay-ms`,
ten seconds in CI). It reproduces the slow-runner case where the first visible
text arrives long after the request, which the suite's screen-event waits now
allow for.

`startup_resize_smoke.py` pauses the PTY output right after the alternate screen
opens. It checks that a resize in that gap redraws the first screen at the new
size without a key, and that Esc typed during the pause or before the start still
opens the workspace screen. It runs on Linux only:

```sh
venv="${TMPDIR:-/tmp}/leg-pty-test-venv"
"${venv}/bin/python" companions/leg-tui/tests/startup_resize_smoke.py \
  --tui-bin companions/target/debug/leg-tui \
  --leg-bin target/debug/leg \
  --supervisor-bin companions/target/debug/leg-ui-supervisor
```

Issue #183 adds a native Linux/Windows paired responsiveness gate and a Windows
ConPTY behavior harness. The gate records its 30-second idle CPU counters and
keeps native core/controller failures unmet until fixed or tracked by a linked
issue. Thresholds, baseline rules, report contents, and the Windows runner's
lack of a Windows Terminal frontend are documented in
[`ui-experiments.md`](ui-experiments.md#tui-responsiveness-harness-182).
Run [37891673575](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575)
tested CI revision `b921d3f` for PR head `8d0478d`. Final p95 latency across
the eight comparable action/size groups ranged from 32.722–41.410 ms on Linux
and 46.255–61.386 ms on Windows; all groups passed. Cached history/inspector
opening measured 10.281/16.071 ms on the Linux baseline and 33.673/41.203 ms
on final; Windows measured 13.887/28.258 ms on baseline and 35.414/56.167 ms
on final. Final idle CPU was 0.100% on Linux and 0.417% on Windows, under the
1% limit. The baseline palette result is `not_comparable` because it has no
palette. The full Windows ConPTY report passed all nine checks, including
Chinese/emoji multiline paste, resize recovery, `NO_COLOR`, clipboard save
fallback, terminal restoration, Stop process-tree cleanup, background
switching, retry cancellation, and busy rejection. Stop, retry cancellation,
and busy rejection each left the fixture request count at one, with no prompt
replayed. Windows uses pywinpty 3.0.5 for timing and 2.0.15 for behavior; the
runner has no Windows Terminal frontend.

Reports: [Linux comparison](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575/artifacts/11599321737),
[Windows comparison](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575/artifacts/11598638324),
and [full Windows behavior](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575/artifacts/11599295198).

Command-palette captures are checked in at
[48x24](../companions/leg-tui/tests/captures/command-palette-48x24.txt),
[80x24](../companions/leg-tui/tests/captures/command-palette-80x24.txt), and
[120x40](../companions/leg-tui/tests/captures/command-palette-120x40.txt).

Representative fixture captures are checked in at
[48x24](../companions/leg-tui/tests/captures/workbench-48x24.txt),
[80x24](../companions/leg-tui/tests/captures/workbench-80x24.txt), and
[120x40](../companions/leg-tui/tests/captures/workbench-120x40.txt).
