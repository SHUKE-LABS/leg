#!/usr/bin/env python3
"""Linux PTY smoke test for input and resizes that arrive while leg-tui starts."""

from __future__ import annotations

import argparse
import os
import select
import sys
import tempfile
import termios
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pty_smoke  # noqa: E402  (the smoke helpers are a script, not a package)


ENTER_ALTERNATE_SCREEN = b"\x1b[?1049h"
START_ROWS, START_COLUMNS = 24, 80
RESIZED_ROWS, RESIZED_COLUMNS = 48, 51
START_TIMEOUT_SECONDS = 30.0
REDRAW_TIMEOUT_SECONDS = 5.0
SETUP_ATTEMPTS = 5


class PausedStart:
    """A TUI whose output is stopped between the alternate screen and the first frame."""

    def __init__(self, args: argparse.Namespace, root: Path, typed_ahead: bytes) -> None:
        workspace = root / "workspace"
        workspace.mkdir()
        env = os.environ.copy()
        env.update({"TERM": "xterm-256color", "LEG_UI_STATE_DIR": str(root / "state")})
        # The setup screen asks for the provider key; this smoke tests the
        # start, so it carries a credential and stays away from that screen.
        pty_smoke.with_trial_credential(env)
        command = [
            str(Path(args.tui_bin).resolve()),
            "--leg-bin",
            str(Path(args.leg_bin).resolve()),
            "--supervisor-bin",
            str(Path(args.supervisor_bin).resolve()),
        ]
        self.master_fd, self.slave_fd, self.child, _ = pty_smoke.spawn_in_pty(
            command, env, rows=START_ROWS, columns=START_COLUMNS, cwd=workspace
        )
        self.output = bytearray()
        try:
            if typed_ahead:
                os.write(self.master_fd, typed_ahead)
            self._pause_after_alternate_screen()
        except BaseException:
            self.close()
            raise

    def _pause_after_alternate_screen(self) -> None:
        deadline = time.monotonic() + START_TIMEOUT_SECONDS
        while ENTER_ALTERNATE_SCREEN not in self.output:
            assert self.child.poll() is None, (
                f"TUI exited during the start; exit={self.child.returncode}; "
                f"output={bytes(self.output)!r}"
            )
            assert time.monotonic() < deadline, "the alternate screen never opened"
            if select.select([self.master_fd], [], [], 0.1)[0]:
                self.output.extend(os.read(self.master_fd, 8192))
        termios.tcflow(self.slave_fd, termios.TCOOFF)

    def first_frame_is_pending(self) -> bool:
        """Wait until the TUI blocks on writing the first frame.

        The frame's size is read by then. A fixed delay is not enough: a slow
        disk can hold the catalog setup, and then the size is read too late to
        be stale. Returns False when the frame was drawn before the pause.
        """
        deadline = time.monotonic() + START_TIMEOUT_SECONDS
        while True:
            blocked = self._is_blocked_on_stdout()
            pty_smoke.drain_for(self.master_fd, self.output, 0.05)
            if "┌".encode() in self.output:
                return False
            if blocked:
                return True
            assert self.child.poll() is None, (
                f"TUI exited during the pause; exit={self.child.returncode}"
            )
            assert time.monotonic() < deadline, "the first frame was never written"

    def _is_blocked_on_stdout(self) -> bool:
        # The fields are the syscall number and its arguments, or just "running".
        # Of the startup's blocking calls, only write() has stdout (1) first.
        fields = Path(f"/proc/{self.child.pid}/syscall").read_text().split()
        return len(fields) > 1 and fields[1] == "0x1"

    def resume(self) -> None:
        termios.tcflow(self.slave_fd, termios.TCOON)

    def close(self) -> None:
        try:
            pty_smoke.kill_owned_process_group(self.child)
        finally:
            os.close(self.master_fd)
            os.close(self.slave_fd)


def with_paused_start(args: argparse.Namespace, check, typed_ahead: bytes = b"") -> None:
    # The TUI can draw before the pause takes effect. Such a start does not
    # exercise the gap, so it is discarded instead of counted as a pass.
    for _ in range(SETUP_ATTEMPTS):
        with tempfile.TemporaryDirectory(prefix="leg-tui-startup-pty-") as temporary:
            start = PausedStart(args, Path(temporary), typed_ahead)
            try:
                if start.first_frame_is_pending():
                    check(start)
                    return
            finally:
                start.close()
    raise AssertionError(
        f"the first frame was drawn before the output pause in {SETUP_ATTEMPTS} starts"
    )


def is_complete_warning_frame(capture: pty_smoke.TerminalCapture) -> bool:
    """Whether the warning dialog fills the resized screen and shows all of its text."""
    lines = [line.strip() for line in capture.text().splitlines() if line.strip()]
    return (
        len(lines) > 2
        and lines[0].startswith("┌")
        and lines[0].endswith("┐")
        and lines[-1].startswith("└")
        and lines[-1].endswith("┘")
        and all(line[0] == line[-1] == "│" for line in lines[1:-1])
        and capture.contains(pty_smoke.WARNING)
    )


def check_resize(start: PausedStart) -> None:
    pty_smoke.resize_pty(start.slave_fd, RESIZED_ROWS, RESIZED_COLUMNS)
    capture = pty_smoke.TerminalCapture(rows=RESIZED_ROWS, columns=RESIZED_COLUMNS)
    capture.feed(bytes(start.output))
    start.resume()
    deadline = time.monotonic() + REDRAW_TIMEOUT_SECONDS
    while not is_complete_warning_frame(capture):
        assert time.monotonic() < deadline, (
            f"no complete {RESIZED_COLUMNS}-column frame within "
            f"{REDRAW_TIMEOUT_SECONDS:.0f}s of a resize during the start:\n{capture.text()}"
        )
        # Without the child argument: its process scan can use up the whole
        # duration on a busy machine, and then nothing is read.
        pty_smoke.drain_for(start.master_fd, capture, 0.05)


def check_workspace_opens(start: PausedStart) -> None:
    capture = pty_smoke.TerminalCapture(rows=START_ROWS, columns=START_COLUMNS)
    capture.feed(bytes(start.output))
    start.resume()
    pty_smoke.read_until(start.master_fd, start.child, capture, "Choose a workspace")


def check_escape_during_pause(start: PausedStart) -> None:
    os.write(start.master_fd, b"\x1b")
    check_workspace_opens(start)


def main() -> None:
    if sys.platform != "linux":
        raise SystemExit("startup_resize_smoke.py requires Linux")
    parser = argparse.ArgumentParser()
    parser.add_argument("--tui-bin", required=True)
    parser.add_argument("--leg-bin", required=True)
    parser.add_argument("--supervisor-bin", required=True)
    args = parser.parse_args()
    with_paused_start(args, check_resize)
    with_paused_start(args, check_escape_during_pause)
    # The startup poll itself finds this key and must leave it for the main loop.
    with_paused_start(args, check_workspace_opens, typed_ahead=b"\x1b")
    print("leg-tui startup resize PTY checks passed")


if __name__ == "__main__":
    main()
