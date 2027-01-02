#!/usr/bin/env python3
"""Behavior tests for ios/tests/collect-crash-reports.py."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "ios" / "tests" / "collect-crash-reports.py"
STARTED = 1_800_000_000


class CollectCrashReportsTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.marker = root / "job-started"
        self.marker.touch()
        os.utime(self.marker, (STARTED, STARTED))
        self.reports = root / "reports"
        self.reports.mkdir()
        self.output = root / "output"

    def add(self, name, body=None, age=-5):
        """A report as macOS writes it, `age` seconds older than the job."""
        if body is None:
            body = json.dumps({"userID": os.getuid()}, indent=2)
        path = self.reports / name
        path.write_text('{"app_name":"LegHost"}\n' + body, encoding="utf-8")
        os.utime(path, (STARTED - age, STARTED - age))
        return path

    def collect(self, *directories):
        """The log of the script, and the names it collected."""
        result = subprocess.run(
            [sys.executable, SCRIPT, self.marker, self.output, *(directories or [self.reports])],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        names = sorted(os.listdir(self.output)) if self.output.exists() else []
        return result.stdout, names

    def test_only_the_reports_of_this_job_are_collected(self):
        own = self.add("LegHost-own.ips")
        self.add("LegHost-earlier.ips", age=5)
        self.add("LegHost-other-runner.ips", json.dumps({"userID": os.getuid() + 1}))
        self.add("voicebankingd-own.ips")
        log, names = self.collect()
        self.assertEqual(names, [own.name])
        self.assertEqual((self.output / own.name).read_bytes(), own.read_bytes())
        self.assertNotIn("::warning::", log)

    def test_a_malformed_report_gives_a_warning_and_the_rest_is_collected(self):
        bodies = ["", "{", "[]", "{}", '{"userID": "551"}']
        for number, body in enumerate(bodies):
            self.add(f"LegHost-{number}.ips", body)
        self.add("LegHost-own.ips")
        log, names = self.collect()
        self.assertEqual(names, ["LegHost-own.ips"])
        for number in range(len(bodies)):
            self.assertRegex(log, rf"::warning::.*LegHost-{number}\.ips")

    @unittest.skipIf(os.getuid() == 0, "root reads every file")
    def test_an_unreadable_report_gives_a_warning_and_the_rest_is_collected(self):
        self.add("LegHost-locked.ips").chmod(0)
        self.add("LegHost-locked-earlier.ips", age=5).chmod(0)
        self.add("LegHost-own.ips")
        log, names = self.collect()
        self.assertEqual(names, ["LegHost-own.ips"])
        self.assertRegex(log, r"::warning::.*LegHost-locked\.ips")
        self.assertNotIn("earlier", log)

    @unittest.skipIf(os.getuid() == 0, "root lists every directory")
    def test_an_unreadable_directory_gives_a_warning(self):
        locked = self.reports.parent / "locked"
        locked.mkdir(mode=0)
        self.add("LegHost-own.ips")
        log, names = self.collect(locked, self.reports)
        self.assertEqual(names, ["LegHost-own.ips"])
        self.assertRegex(log, r"::warning::.*locked")

    def test_a_job_without_a_crash_collects_nothing(self):
        log, names = self.collect(self.reports, self.reports.parent / "missing")
        self.assertEqual((log, names), ("", []))


if __name__ == "__main__":
    unittest.main()
