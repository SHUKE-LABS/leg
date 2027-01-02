# leg architecture

`leg` is the standalone CLI client split out of
[`SHUKE-LABS/baton`](https://github.com/SHUKE-LABS/baton). It is a thin,
single-binary front end over one of baton's participant paths — the
**local path** (`LocalParticipant` + `Transport`), where one reply is one
user turn of Claude Messages-API calls. `leg ask`, `leg session` (with `--resume`), and
`leg log show`/`log replay` cover one-shot prompts, interactive multi-turn
REPL sessions, and JSONL trail inspection/replay respectively; `leg exchange`
covers the external-agent integration surface (see baton's
`docs/external-agent.md`).

Messages are ordered content blocks — `text`, `tool_use`, and
`tool_result` — so a reply's tool calls, and the tool results sent back on a
follow-up turn, round-trip through the transport, the JSONL trail, and
`leg session --resume`; each reply carries a structured `stop_reason`.
Text-only traffic stays byte-identical to the plain-string format. A tool
loop (`src/tools.rs`) wraps the transport: while a reply's `stop_reason` is
`tool_use`, it runs each call through a registry of synchronous handlers and
sends the `tool_result` blocks back, stopping after 10 tool-use rounds per
user turn. The registered tools are `read`, `write`, `edit`, and `bash`.
`read` and `write` share an in-process read-set. The `bash` tool
(`src/tools/bash.rs`) runs one `bash -lc <command>` synchronously in the
caller's working directory and OS identity. Its timeout defaults to 120 seconds
and can be configured with the positive-integer `LEG_BASH_TIMEOUT_SECS`
environment variable; an explicit per-call timeout overrides that default.
Timeout results retain partial stdout/stderr and report exit code 124. A
timeout or interrupt terminates the shell and descendants, by force after a
50 ms graceful period (Windows uses a job object); on Unix, background
processes survive a normal exit. The tool stops draining inherited output pipes
after a 2-second guard. Each output stream is capped at 2000 lines or 50 KB with
head/tail truncation and an omitted-byte count. The JSON tool result includes wall time,
status, exit code, and separate stdout/stderr fields. The tool loop persists
each dispatched round on the trail
as a `tool_round` line (the `tool_use` reply's blocks), then per
call a `tool_call` line and one matching `tool_result` line — enough for
`--resume` to rebuild the turn's history verbatim.

`leg` owns none of the A2A envelope, multi-participant orchestration,
mailbox, or session-supervision machinery — that is baton's job. For the
full harness model (participant paths, the `baton.message/v1` envelope, the
module layout), see baton's
[`docs/architecture.md`](https://github.com/SHUKE-LABS/baton/blob/main/docs/architecture.md).

## The guest boundary

`leg guest` (`src/guest.rs`) is a separate surface from the tool loop: it
inspects and provisions the Alpine guest an iSH host runs, and it never runs
on the host's behalf. The flow is approval-gated and pinned.

- The candidate is read from the repository index that the guest's own `apk`
  downloaded and signature-verified, so the reported version, byte counts, and
  checksum are the ones the install would use. A preview resolves it against a
  throwaway cache directory, so the guest's packages and cache stay untouched.
- The package name comes from a four-entry allowlist — `bash`, `ffmpeg`,
  `python3`, `ripgrep` — and the version, repository, and apk arguments come
  from the index and from fixed templates. No caller-supplied package name,
  version, or apk argument reaches the package manager.
- A preview issues a one-time approval token bound to the exact snapshot; the
  approval re-resolves that snapshot and installs nothing if it changed. The
  install runs `apk` with fixed arguments against the pinned repositories, and
  the installed executable is verified afterwards.
- Every failure is a structured error with a machine-readable reason and a
  remediation, and a failed request leaves the guest unchanged. The install, the
  executable verification, and the state write are one transaction: a failure in
  any of them removes the package again and puts the state record back. A
  package the guest already holds at another version is refused before anything
  is touched, because the install would replace that version and a failed
  install could not put it back.

The provisioned tools are ordinary Alpine packages inside the guest. They
cannot grant native iOS or Android permissions, and the guest commands do not
change how the desktop binaries install packages.

## The capability bridge

`leg-bridge` (`src/bridge.rs`) is the guest-side endpoint of the mobile
capability bridge. It is a protocol boundary, not a capability
implementation: a mobile Skill calls it through the existing `bash` tool, and
it carries one request to the host that owns the native permission, and one
answer back. The desktop agent core, the tool registry, and the Skills
registry are unchanged.

- The request is one line of JSON with a version, a request id, a capability
  name, a structured input, and — when an approval is redeemed — the token an
  earlier answer issued. The answer is one line of JSON with exactly one of
  six statuses: `ok`, `approval_required`, `denied`, `cancelled`,
  `unavailable`, or `error`.
- Every request is validated before it reaches the host (`src/bridge/protocol.rs`):
  an unknown version, an unknown capability, an unknown field, a malformed
  document, an oversized request, a reused request id, and a path that is not
  relative and normalized are refused with a bounded structured error, so no
  dispatch happens.
- The host owns the transport, the permission prompt, the dispatch, the
  cancellation, and the user confirmation; the bridge reaches it through the
  `HostAdapter` seam (`src/bridge/adapter.rs`). The desktop crate ships the
  seam and the two transports the contract names — a Unix socket, and for
  Android a paired loopback connection (`src/bridge/loopback.rs`). A mobile host
  does not add a desktop tool or change Skills discovery. Without a host the
  bridge answers `unavailable`.
- The iOS host (`ios/LegHost/BridgeListener.swift`) listens on a private
  per-generation socket that the vendored iSH maps to the guest endpoint
  `/run/leghost-bridge.sock`, checks every request again — including the
  RFC 8785 digest of the input — asks the user itself before an export or a
  Shortcut run, and serves Photos, Files, and Shortcuts through an adapter
  each. It installs
  the bundled `mobile-media-files` Skill into the guest's `~/.agents/skills`
  before the guest starts.
- The Android host (`android/host/`) is an app of its own beside Termux. It
  listens on 127.0.0.1, accepts only a guest that proves the pairing secret, and
  serves `media.search`, `media.export`, `files.import`, and `files.export`.
- An approval is bound to the capability and the digest of the input
  (`src/bridge/state.rs`). A capability that needs consent performs no side
  effect until the Skill replays the matching token with a fresh request id,
  the same capability, and the same input; the host verifies the token before
  it acts.
- The guest-local ledger keeps the request ids, their digests, and the
  approval bindings. It is written under an exclusive lock on the state
  directory, and the lock is held from the moment the ledger is read until
  the request is answered, so two invocations that share the state directory
  cannot dispatch the same request id.
- Every request has a deadline and a cancellation path, and the bridge writes
  an audit summary that carries request metadata and the *shape* of the input
  — never provider credentials, photo contents, file contents, or shortcut
  inputs.

The [capability bridge contract](capability-bridge.md) defines the schemas,
the capability names, the approval semantics, the limits, the audit summary,
and the rule a platform adapter has to keep: an adapter maps a request onto
the host API the capability names, and it must not widen the guest's reach.
