#!/usr/bin/env python3
"""Behavior tests for scripts/reuse-ios-result.py using local Git and a fake gh."""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "reuse-ios-result.py"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"

# Answers from the files of GH_REPLIES; a missing file is a failed read.
FAKE_GH = r"""#!/usr/bin/env bash
set -euo pipefail
url="${!#}"
case "${url}" in
    "repos/o/r/actions/workflows/ci.yml/runs?head_sha=${EXPECTED_PARENT}&event=pull_request") reply=runs ;;
    "repos/o/r/actions/runs/7/jobs?"*) reply=jobs ;;
    *) echo "unexpected request ${url}" >&2; exit 90 ;;
esac
cat "${GH_REPLIES}/${reply}.json"
"""


class ReuseIosResultTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.repo = root / "repo"
        self.replies = root / "replies"
        self.bin = root / "bin"
        for directory in (self.repo, self.replies, self.bin):
            directory.mkdir()
        gh = self.bin / "gh"
        gh.write_text(FAKE_GH, encoding="utf-8")
        gh.chmod(0o755)

        workflow = WORKFLOW.read_text(encoding="utf-8")
        self.ios_paths = re.search(r"^ +IOS_PATHS: '(.+)'$", workflow, re.M).group(1)

        self.git("init", "-q", "-b", "main")
        copy = self.repo / ".github" / "workflows" / "ci.yml"
        copy.parent.mkdir(parents=True)
        shutil.copy(WORKFLOW, copy)
        self.commit("README.md")
        self.git("switch", "-q", "-c", "topic")
        self.parent = self.commit("ios/App.swift")

        job = workflow.split("\n  ios-bridge-lifecycle:\n")[1].split("\n    steps:\n")[0]
        shards = re.findall(r"\bshard: (\S+)", job)
        self.assertIn("host", shards)
        self.checks = ["ios-shortcut-bridge"] + [
            f"ios-bridge-lifecycle ({shard})" for shard in shards
        ]
        self.reply_runs([{"id": 7, "run_number": 2}, {"id": 6, "run_number": 1}])
        self.reply_jobs([(check, "success") for check in self.checks])

    def git(self, *arguments):
        identity = ("-c", "user.name=t", "-c", "user.email=t@example.com")
        return subprocess.run(
            ("git", *identity, *arguments),
            cwd=self.repo, check=True, capture_output=True, text=True,
        ).stdout.strip()

    def commit(self, path):
        file = self.repo / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text("changed\n", encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", path)
        return self.git("rev-parse", "HEAD")

    def update_with(self, path):
        self.git("switch", "-q", "main")
        self.commit(path)
        self.git("switch", "-q", "topic")
        self.git("merge", "-q", "--no-ff", "--no-edit", "main")
        return self.git("rev-parse", "HEAD")

    def reply_runs(self, runs):
        (self.replies / "runs.json").write_text(json.dumps({"workflow_runs": runs}))

    def reply_jobs(self, *pages):
        (self.replies / "jobs.json").write_text(json.dumps([
            {"jobs": [{"name": name, "conclusion": conclusion} for name, conclusion in page]}
            for page in pages
        ]))

    def decide(self, head):
        result = subprocess.run(
            [sys.executable, SCRIPT, head],
            cwd=self.repo, check=True, capture_output=True, text=True,
            env={
                **os.environ,
                "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
                "GH_REPLIES": str(self.replies),
                "EXPECTED_PARENT": self.parent,
                "GITHUB_REPOSITORY": "o/r",
                "IOS_PATHS": self.ios_paths,
            },
        )
        self.reason = result.stderr
        return dict(line.split("=", 1) for line in result.stdout.splitlines())

    def assert_reuses(self, head):
        outputs = self.decide(head)
        self.assertEqual(outputs["run_ios"], "false", self.reason)
        self.assertEqual(outputs["ios_reused_from"], self.parent)
        self.assertCountEqual(json.loads(outputs["ios_checks"]), self.checks)

    def assert_runs(self, head, reason):
        self.assertEqual(self.decide(head), {"run_ios": "true"})
        self.assertIn(reason, self.reason)

    def test_an_update_without_an_ios_path_reuses_a_green_result(self):
        self.assert_reuses(self.update_with("Cargo.toml"))

    def test_an_ios_guide_is_not_an_ios_path(self):
        self.assert_reuses(self.update_with("ios/RELEASE.md"))

    def test_a_parent_that_reused_a_result_counts_as_green(self):
        self.reply_jobs(
            [("ios-shortcut-bridge", "skipped"),
             ("ios-bridge-lifecycle (${{ matrix.shard }})", "skipped")],
            [(check, "success") for check in self.checks],
        )
        self.assert_reuses(self.update_with("Cargo.toml"))

    def test_an_update_with_an_ios_path_runs_the_jobs(self):
        for path in ("ios/Other.swift", "ios/中文.swift"):
            with self.subTest(path=path):
                self.parent = self.git("rev-parse", "HEAD")
                self.assert_runs(self.update_with(path), f"changes {path}")

    def test_a_job_that_did_not_pass_on_the_parent_runs_the_jobs(self):
        head = self.update_with("Cargo.toml")
        for conclusion in ("failure", "cancelled", None, "skipped"):
            with self.subTest(conclusion=conclusion):
                jobs = [(check, "success") for check in self.checks[:-1]]
                self.reply_jobs(jobs + [(self.checks[-1], conclusion)])
                self.assert_runs(head, f"{self.checks[-1]} did not pass")

    def test_a_job_that_the_parent_did_not_have_runs_the_jobs(self):
        self.reply_jobs([(check, "success") for check in self.checks[:-1]])
        self.assert_runs(self.update_with("Cargo.toml"), "no job")

    def test_a_parent_without_a_run_runs_the_jobs(self):
        self.reply_runs([])
        self.assert_runs(self.update_with("Cargo.toml"), "no pull request run")

    def test_a_head_that_is_not_a_merge_commit_runs_the_jobs(self):
        self.assert_runs(self.commit("Cargo.toml"), "not a merge commit")

    def test_a_failed_read_runs_the_jobs(self):
        head = self.update_with("Cargo.toml")
        for reply in ("jobs.json", "runs.json"):
            with self.subTest(reply=reply):
                (self.replies / reply).unlink()
                self.assert_runs(head, "gh api failed")


if __name__ == "__main__":
    unittest.main()
