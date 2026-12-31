#!/usr/bin/env bash
#
# Run the lifecycle and the preflight tests of the iOS host.
#
# The tests drive the state machine of the session and the checks the host
# makes before it touches the guest root. They need a simulator, but no
# guest: the host they drive is a fake one the test controls.
#
# With --session-client it runs only the tests of the session client. They
# start the real guest, so they get a process of their own, and the simulator
# must not hold a saved provider.
#
# Usage: ios/tests/run-lifecycle-tests.sh [--udid <simulator udid>] [--session-client]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PROJECT="${ROOT}/ios/LegHost.xcodeproj"
SCHEME="LegHost"
DERIVED_DATA="${ROOT}/build/dd"
TEST_CLASS="LegHostTests"
SESSION_CLIENT_CLASS="LegHostTests/GuestSessionClientTests"

export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"

udid=""
selection=(-only-testing:"${TEST_CLASS}" -skip-testing:"${SESSION_CLIENT_CLASS}")
while [[ $# -gt 0 ]]; do
    case "$1" in
    --udid)
        udid="${2:-}"
        shift 2
        ;;
    --session-client)
        selection=(-only-testing:"${SESSION_CLIENT_CLASS}")
        shift
        ;;
    *)
        echo "error: unknown argument ${1}" >&2
        exit 2
        ;;
    esac
done

if [[ -z "${udid}" ]]; then
    udid="$(xcrun simctl list devices booted |
        sed -n 's/.*(\([0-9A-Fa-f-]\{36\}\)) (Booted).*/\1/p' | head -n 1)"
fi
if [[ -z "${udid}" ]]; then
    echo "error: no booted simulator. Boot one or pass --udid." >&2
    exit 1
fi
echo "simulator: ${udid}"

xcodebuild test \
    -project "${PROJECT}" \
    -scheme "${SCHEME}" \
    -sdk iphonesimulator \
    -destination "platform=iOS Simulator,id=${udid}" \
    -derivedDataPath "${DERIVED_DATA}" \
    "${selection[@]}"

echo "lifecycle tests passed"
