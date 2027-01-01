#!/usr/bin/env python3
"""Decide if an updated pull request can reuse the iOS result of its last head.

Usage: reuse-ios-result.py HEAD_SHA

An update merges main into the branch, so the first parent P of the new head is
the head before the update. The iOS result of P holds when P..HEAD has no path
that matches IOS_PATHS and every iOS job passed on P. Prints the step outputs
of the decision to stdout and its reason to stderr. In every other case, and
when a read fails, the decision is to run the iOS jobs.

Environment: IOS_PATHS (regex), GITHUB_REPOSITORY, and GH_TOKEN for `gh api`.
"""

import json
import os
import re
import subprocess
import sys
from pathlib import Path


WORKFLOW = Path(".github/workflows/ci.yml")


class RunJobs(Exception):
    """The reason to run the iOS jobs."""


def output(*command):
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode != 0:
        raise RunJobs(f"{' '.join(command[:2])} failed: {result.stderr.strip()}")
    return result.stdout


def ios_checks():
    """The name of each check that a full iOS run reports."""
    shards = re.findall(r"^ +- shard: (\S+)$", WORKFLOW.read_text(encoding="utf-8"), re.M)
    if not shards:
        raise RunJobs(f"no shard found in {WORKFLOW}")
    return ["ios-shortcut-bridge"] + [f"ios-bridge-lifecycle ({shard})" for shard in shards]


def jobs_of(commit):
    """The jobs of the newest pull request run of the workflow on the commit."""
    api = f"repos/{os.environ['GITHUB_REPOSITORY']}/actions"
    query = f"head_sha={commit}&event=pull_request"
    runs = json.loads(output("gh", "api", f"{api}/workflows/{WORKFLOW.name}/runs?{query}"))
    if not runs["workflow_runs"]:
        raise RunJobs(f"no pull request run on {commit}")
    run = max(runs["workflow_runs"], key=lambda run: run["run_number"])
    url = f"{api}/runs/{run['id']}/jobs?filter=latest&per_page=100"
    pages = json.loads(output("gh", "api", "--paginate", "--slurp", url))
    return [job for page in pages for job in page["jobs"]]


def reusable_parent(head, checks):
    parents = output("git", "rev-list", "--parents", "-n", "1", head).split()[1:]
    if len(parents) < 2:
        raise RunJobs(f"{head} is not a merge commit")
    parent = parents[0]

    # Without -z, Git quotes a path that is not ASCII and the pattern misses it.
    changed = output("git", "diff", "--no-renames", "--name-only", "-z", f"{parent}..{head}")
    ios_paths = re.compile(os.environ["IOS_PATHS"])
    for path in changed.split("\0"):
        if ios_paths.search(path):
            raise RunJobs(f"the update from {parent} changes {path}")

    conclusions = {}
    for job in jobs_of(parent):
        conclusions.setdefault(job["name"], set()).add(job["conclusion"])
    for check in checks:
        found = conclusions.get(check, set())
        # A head that reused a result has a skipped row beside the passed one.
        if "success" not in found or found - {"success", "skipped"}:
            raise RunJobs(f"{check} did not pass on {parent}: {found or 'no job'}")
    return parent


def main():
    head = sys.argv[1]
    try:
        checks = ios_checks()
        parent = reusable_parent(head, checks)
    except Exception as error:  # An unexpected reply must not skip the jobs.
        print(f"running the iOS jobs: {error!r}", file=sys.stderr)
        print("run_ios=true")
        return
    print(f"reusing the iOS result of {parent}", file=sys.stderr)
    print("run_ios=false")
    print(f"ios_reused_from={parent}")
    print(f"ios_checks={json.dumps(checks)}")


if __name__ == "__main__":
    main()
