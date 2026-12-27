#!/usr/bin/env python3
"""Unit checks for the PTY smoke helpers that wait for terminal events."""

from __future__ import annotations

import os
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pty_smoke  # noqa: E402  (the smoke helpers are a script, not a package)


class ReadUntilTimeoutTests(unittest.TestCase):
    def test_read_until_fails_when_the_expected_text_never_appears(self) -> None:
        master_fd, slave_fd = os.pipe()
        child = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(30)"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        capture = pty_smoke.TerminalCapture()
        try:
            with self.assertRaises(AssertionError) as raised:
                pty_smoke.read_until(
                    master_fd, child, capture, "text that is never drawn", timeout=0.5
                )
            self.assertIn(
                "timed out waiting for visible screen text",
                str(raised.exception),
            )
        finally:
            os.close(master_fd)
            os.close(slave_fd)
            child.kill()
            child.wait(timeout=5)

    def test_read_until_default_outlasts_the_reproduced_provider_delay(self) -> None:
        default_timeout = pty_smoke.read_until.__defaults__[-1]
        self.assertGreater(
            default_timeout,
            pty_smoke.SLOW_FIRST_CHUNK_DELAY_MS / 1000,
            "the screen-event wait must outlast the slow first chunk the "
            "background session smoke reproduces",
        )


if __name__ == "__main__":
    unittest.main()
