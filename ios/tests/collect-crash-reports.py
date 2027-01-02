#!/usr/bin/env python3
"""Copy the crash reports of LegHost that this job caused.

Usage: collect-crash-reports.py MARKER OUTPUT [DIRECTORY ...]

MARKER is a file made at the start of the job. A report belongs to the job when
it is not older than MARKER and names the current user: the CI runners of one
Mac run as different users and share /Library/Logs/DiagnosticReports. A report
that cannot be read or parsed gives a warning and never a failure, so the
upload after it still gets the rest.
"""

import json
import os
import sys
from pathlib import Path


DIRECTORIES = [
    Path("/Library/Logs/DiagnosticReports"),
    Path.home() / "Library/Logs/DiagnosticReports",
]


def warn(message):
    print(f"::warning::{message}")


def user_of(report):
    """The user ID in a report: a line with a JSON header, then a JSON body."""
    body = json.loads(report.partition(b"\n")[2])
    user = body.get("userID") if isinstance(body, dict) else None
    if not isinstance(user, int):
        raise ValueError("no userID")
    return user


def collect(started, output, directory):
    try:
        names = sorted(os.listdir(directory))
    except FileNotFoundError:
        return
    except OSError as error:
        warn(f"cannot list the crash reports: {error}")
        return
    for name in names:
        if not (name.startswith("LegHost") and name.endswith(".ips")):
            continue
        path = directory / name
        try:
            if path.stat().st_mtime_ns < started:
                continue
            report = path.read_bytes()
            if user_of(report) != os.getuid():
                continue
            output.mkdir(parents=True, exist_ok=True)
            (output / name).write_bytes(report)
        except (OSError, ValueError) as error:
            warn(f"cannot collect the crash report {path}: {error}")
            continue
        print(f"collected {path}")


def main():
    marker, output, *directories = map(Path, sys.argv[1:])
    started = marker.stat().st_mtime_ns
    for directory in directories or DIRECTORIES:
        collect(started, output, directory)


if __name__ == "__main__":
    main()
