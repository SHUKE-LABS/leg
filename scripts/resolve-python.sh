#!/usr/bin/env bash
# Prints the path of a Python that can run the trial scripts.
#
# The organization's own Macs cannot use actions/setup-python: every version
# of that action pins its macOS tool cache to /Users/runner/hostedtoolcache,
# and the runner account cannot create /Users/runner. The trial scripts need
# Python 3.10 or newer for their runtime types, so the Mac's own Python is
# used, and Homebrew provides one when the machine has none.
set -euo pipefail

minimum_major=3
minimum_minor=10
preferred="${1:-}"

version_of() {
    "$1" -c \
        'import sys; print("%d.%d" % sys.version_info[:2])' 2>/dev/null || true
}

usable() {
    local version
    version="$(version_of "$1")"
    [[ -n "$version" ]] || return 1
    local major="${version%%.*}"
    local minor="${version##*.}"
    ((major > minimum_major || (major == minimum_major && minor >= minimum_minor)))
}

resolve() {
    local candidate
    for candidate in python3.15 python3.14 python3.13 python3.12 python3.11 python3; do
        command -v "${candidate}" >/dev/null 2>&1 || continue
        if usable "${candidate}"; then
            command -v "${candidate}"
            return 0
        fi
    done
    return 1
}

if [[ -n "${preferred}" ]]; then
    if command -v "python${preferred}" >/dev/null 2>&1 && usable "python${preferred}"; then
        command -v "python${preferred}"
        exit 0
    fi
fi

if python_bin="$(resolve)"; then
    printf '%s\n' "${python_bin}"
    exit 0
fi

if command -v brew >/dev/null 2>&1; then
    # Homebrew logs on stdout, and stdout carries the answer: keep the log on
    # stderr so the caller reads one path.
    brew install "python@${preferred:-3.12}" >&2
    if python_bin="$(resolve)"; then
        printf '%s\n' "${python_bin}"
        exit 0
    fi
fi

echo "no Python ${minimum_major}.${minimum_minor} or newer on this runner" >&2
exit 1
