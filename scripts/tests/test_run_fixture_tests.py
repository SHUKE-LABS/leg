#!/usr/bin/env python3
"""Behavior tests for ios/tests/run-fixture-tests.sh with a stub xcodebuild."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "ios" / "tests" / "run-fixture-tests.sh"

# Run N takes the Nth word of OUTCOMES. Like the real one, it refuses a bundle
# that is already there.
FAKE_XCODEBUILD = r"""#!/usr/bin/env bash
set -euo pipefail
while [[ $# -gt 0 ]]; do
    case "$1" in
        -resultBundlePath) bundle="$2"; shift ;;
        -only-testing:*) test="${1##*/}" ;;
    esac
    shift
done
echo "${test}" >>"${RUNS}"
run="$(wc -l <"${RUNS}" | tr -d ' ')"
read -r -a outcomes <<<"${OUTCOMES}"
echo "output of run ${run}"
collide() {
    echo "xcodebuild: error: Existing file at -resultBundlePath \"${bundle:-}\"" >&2
    exit 70
}
if [[ -n "${bundle:-}" ]]; then
    [[ ! -e "${bundle}" ]] || collide
    mkdir "${bundle}"
    echo "${run}" >"${bundle}/run"
fi
outcome="${outcomes[run - 1]}"
[[ "${outcome}" != collide ]] || collide
echo "Test Case '-[LegHostUITests.ChatUITests ${test}]' started."
case "${outcome}" in
    pass) ;;
    fail) exit 65 ;;
    fail-then-collide) collide ;;
    *) echo "unexpected outcome ${outcome}" >&2; exit 90 ;;
esac
"""


class RunFixtureTestsTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.runs = root / "runs"
        self.results = root / "results"
        self.bin = root / "bin"
        self.bin.mkdir()
        no_op = "#!/bin/sh\nexit 0\n"
        for name, body in (("xcodebuild", FAKE_XCODEBUILD), ("xcrun", no_op), ("sleep", no_op)):
            stub = self.bin / name
            stub.write_text(body, encoding="utf-8")
            stub.chmod(0o755)

    def run_script(self, outcomes, *tests, results=True):
        environment = {
            **os.environ,
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "RUNS": str(self.runs),
            "OUTCOMES": outcomes,
            "CHAT_ACTION_RESULTS": str(self.results) if results else "",
        }
        result = subprocess.run(
            ["bash", str(SCRIPT), "--udid", "stub", "--class", "LegHostUITests/ChatUITests", *tests],
            capture_output=True,
            text=True,
            env=environment,
            timeout=30,
        )
        return result, self.runs.read_text(encoding="utf-8").split()

    def bundles(self):
        """The run that wrote each bundle."""
        return {
            bundle.name: int((bundle / "run").read_text(encoding="utf-8"))
            for bundle in self.results.iterdir()
        }

    def test_a_collision_is_run_once_more_and_passes(self):
        result, runs = self.run_script("pass collide pass pass", "testA", "testB", "testC")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(runs, ["testA", "testB", "testB", "testC"])
        for run in range(1, 5):
            self.assertIn(f"output of run {run}\n", result.stdout)
        self.assertIn("Existing file at -resultBundlePath", result.stdout)
        self.assertIn("testB did not start", result.stdout)
        self.assertEqual(
            self.bundles(), {"testA.xcresult": 1, "testB.xcresult": 3, "testC.xcresult": 4}
        )

    def test_a_second_collision_fails(self):
        result, runs = self.run_script("collide collide", "testA")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(runs, ["testA", "testA"])
        self.assertIn("output of run 1\n", result.stdout)
        self.assertIn("output of run 2\n", result.stdout)

    def test_a_started_test_that_fails_is_not_run_again(self):
        for outcome in ("fail", "fail-then-collide"):
            with self.subTest(outcome):
                self.runs.unlink(missing_ok=True)
                result, runs = self.run_script(outcome, f"test-{outcome}")
                self.assertEqual(result.returncode, 1)
                self.assertEqual(runs, [f"test-{outcome}"])

    def test_a_run_without_a_bundle_path_is_not_run_again(self):
        result, runs = self.run_script("collide", "testA", results=False)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(runs, ["testA"])


if __name__ == "__main__":
    unittest.main()
