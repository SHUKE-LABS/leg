# Leg TUI trial bundle

This local terminal interface is experimental. It is a separate trial tool,
not part of the regular `leg` installation or npm package. Do not use a
personal workspace or real provider key for the fixture trial. Tools run as
your OS user; the selected workspace is a working directory, not a sandbox.

## Prerequisites

- A supported Linux or macOS machine matching this bundle's architecture.
- Bash on `PATH` for fixture tasks that execute shell tools.
- A terminal that supports UTF-8 and a clipboard protocol, or the TUI's
  save-to-file copy fallback.
- Python 3 for the local deterministic provider fixture. The fixture uses the
  Python standard library; no Python package is needed at runtime.

The bundle includes `leg`, `leg-ui-supervisor`, `leg-tui`, and the dependency
notices. Running it does not need Cargo, Node, a CDN, or an Internet
connection.

## Build locally

From the repository root, run:

```sh
bash scripts/build-tui-trial.sh --output /tmp/leg-tui-trial-build
```

The command builds `leg` with the root `Cargo.lock`, then builds `leg-tui` and
the shared supervisor with `companions/Cargo.lock`, both in locked mode. Build
prerequisites are Rust 1.89 or newer, Node.js 22 for dependency notices,
Python 3, and `shasum` or `sha256sum`. The archive records the core, TUI, and
Web source revisions, target, versions, and lockfile hashes. These tools are
not needed to run an unpacked bundle.

## Start the deterministic trial

Download a `leg-tui-experimental-*` artifact from a CI run, unpack its
`.tar.gz` archive, and enter the extracted bundle directory. Make a new
disposable workspace outside your personal files. Start the local fixture:

```sh
workspace=$(mktemp -d "${TMPDIR:-/tmp}/leg-tui-trial-workspace.XXXXXX")
printf 'Disposable workspace: %s\n' "$workspace"
python3 companions/trials/fake_provider.py \
  --scenario trial \
  --workspace "$workspace" \
  --port 8765
```

The fixture prints environment settings for its loopback provider. In a second
terminal, change to the extracted bundle directory, apply the printed settings
to that shell, and launch the TUI with a disposable catalog:

```sh
bundle_dir=$PWD
LEG_UI_STATE_DIR="$PWD/.trial-state" ./start-tui.sh
```

The TUI starts in the bundle directory; on the first-run warning, press Esc and
enter the printed disposable workspace path. Follow the shared
tasks and safety gates in `docs/ui-experiments.md`. The fixture uses only its
fake-only key, reports deterministic workspace checks, and makes no paid API
request.

The printed settings give the TUI a credential, so the provider setup screen
stays away. Without a credential in the environment the TUI asks for the key
on its first start and keeps it in the per-user provider file; the trial sets
its credential in the environment instead.

## Keyboard guide

Enter sends; Alt-Enter or Ctrl-J inserts a newline. F3 opens session actions at
every size. The rail stays hidden at 80 columns and appears from 105 columns; F8
toggles it when available. The composer grows with the draft, up to four content
rows. Up/Down move between its rows; in an empty composer they show the previous
and next prompt. `@` at the start of a word lists the workspace files. `?` in an
empty composer, or F1, opens the full key list.
Ctrl-Up/Down focuses the previous or next tool row without editing the draft.
F4 inspects that call; with no focused tool row, it toggles the latest turn
inspector. Esc returns from tool details to the same focused row. The inspector
docks only when the conversation keeps 60 columns and details keep 36;
otherwise it uses an overlay.

Esc or Ctrl-C stops the viewed active turn; Esc first closes what is open. If
the viewed session is idle while other TUI turns run, Ctrl-C opens a named Stop
chooser: Escape cancels, and Enter stops only the selected run while it remains
active. When no TUI turns are active, Ctrl-C saves drafts and exits. Use Ctrl-C
in the fixture terminal to stop the fake provider.

The native Windows build 26300 ConPTY check for `stop_owned_tool_process_tree`
passed. It drives ConPTY directly via pywinpty; Windows Terminal frontend
behavior is outside this check.

## Revisions and human observations

The bundle revision and target are recorded in `bundle-info.json`. The Linux
CI artifact also includes a deterministic validation report, resource
measurements, and the #79 results template. Human fields remain unmeasured
until actual paired observations are collected; fixture success is not a
winner recommendation.

Issue #183's native regression check runs on Linux and Windows when its PR
body contains `Closes #183` or `Part of #183`. Windows CI drives ConPTY through
pywinpty without a Windows Terminal frontend. Timing uses pywinpty 3.0.5; the
behavior checks use 2.0.15. After the #206 parser patch, the emoji paste check
reaches its fixture under 3.0.5, but the TUI does not exit during that check's
Ctrl-C cleanup, so terminal restoration fails. Version 2.0.15's ConPTY reader
adds about 100 ms, so it is limited to behavior checks. Run
[37891673575](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575)
passed both native comparisons and the full Windows behavior gate. Final p95
latency ranged from 32.722–41.410 ms on Linux and 46.255–61.386 ms on Windows.
Cached history/inspector opening measured 10.281/16.071 ms on the Linux baseline
and 33.673/41.203 ms on final; Windows measured 13.887/28.258 ms on baseline
and 35.414/56.167 ms on final. Final idle CPU was 0.100% on Linux and 0.417%
on Windows. The baseline palette result is `not_comparable` because it has no
palette. All nine Windows cases passed, including Stop process-tree cleanup,
retry cancellation, and same-session busy rejection without prompt replay.
The paired responsiveness thresholds, exact Windows commands, report links,
and remaining limitations are described in the repository's
[`UI experiment notes`](../../../docs/ui-experiments.md#tui-responsiveness-harness-182).
Reports: [Linux comparison](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575/artifacts/11599321737),
[Windows comparison](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575/artifacts/11598638324),
and [Windows behavior](https://github.com/SHUKE-LABS/leg/actions/runs/37891673575/artifacts/11599295198).

## Remove the bundle

Stop the TUI and fixture, then remove the extracted bundle and disposable
workspace. In the TUI terminal, remove the bundle:

```sh
cd ..
rm -rf "$bundle_dir"
```

The trial catalog is inside the bundle directory, separate from the regular
`leg` catalog. Removing the bundle removes that trial catalog. In the fixture
terminal, remove the workspace created in that shell:

```sh
rm -rf "$workspace"
```
