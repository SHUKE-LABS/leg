#!/usr/bin/env bash
#
# Run the fixture tests of the iOS host, one test per simulator boot.
#
# The accessibility server of a simulator wedges when a long run of the
# fixture tests drives the app again and again, and the test that follows
# the wedge fails with an accessibility timeout instead of an assertion.
# Every test therefore gets a simulator of its own.
#
# The tests run from the build of `xcodebuild build-for-testing` in build/dd.
# `--class` runs the named tests of another UI test class the same way, such
# as LegHostUITests/BridgeCapabilityUITests; it needs the test ids.
#
# FIXTURE_RESULTS names a directory that holds one result bundle per test.
# Xcode keeps only the last five bundles in build/dd/Logs/Test, so a run that
# keeps the evidence of every test sets the variable.
#
# Usage: ios/tests/run-fixture-tests.sh [--udid <simulator udid>]
#            [--class <target/class> test id ...] [test id ...]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PROJECT="${ROOT}/ios/LegHost.xcodeproj"
SCHEME="LegHost"
DERIVED_DATA="${ROOT}/build/dd"
TEST_CLASS="LegHostUITests/LegHostFixtureUITests"

export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"

ALL_TESTS=(
    testTheSuccessScenarioCompletesOneTurn
    testTheProviderErrorScenarioReportsAServerError
    testTheUnreachableScenarioReportsATransportError
    testTheRuntimeFailureScenarioReportsTheRuntimeDiagnostic
    testAMissingConfigurationIsReportedBeforeTheGuestIsProvisioned
    testTheProviderSetupSavesAndStartsTheFixture
    testTheProviderSetupRejectsInvalidValuesBeforeProvisioning
    testProviderSettingsReplacementIsReadAfterRelaunch
    testProviderSettingsCancelKeepsTheSavedConfiguration
    testClearingProviderSettingsBlocksTheNextLaunch
    testTheOpenAIProvidersAreRefusedBeforeTheGuestIsProvisioned
    testTheRelaunchKeepsTheWorkspaceTheTrailAndTheRequests
    testTheBackgroundInterruptsTheTurnAndKeepsTheTrail
    testTheBackgroundStopsAGuestThatSleeps
    testTheRetryAfterAnInterruptionKeepsTheStateOfTheTurn
    testTheStoppedGuestCannotWriteAfterTheRetry
    testTheStoppedGuestCannotWriteAfterManyRetries
    testTheDeviceFaultsAreReportedBeforeTheGuestIsProvisioned
)

udid=""
tests=()
custom_class=0
while [[ $# -gt 0 ]]; do
    case "$1" in
    --udid)
        udid="${2:-}"
        shift 2
        ;;
    --class)
        TEST_CLASS="${2:-}"
        custom_class=1
        shift 2
        ;;
    *)
        tests+=("$1")
        shift
        ;;
    esac
done
if [[ ${#tests[@]} -eq 0 ]]; then
    if [[ "${custom_class}" -eq 1 ]]; then
        echo "error: --class needs the test ids to run" >&2
        exit 2
    fi
    tests=("${ALL_TESTS[@]}")
fi
if [[ -z "${udid}" ]]; then
    udid="$(xcrun simctl list devices booted |
        sed -n 's/.*(\([0-9A-Fa-f-]\{36\}\)) (Booted).*/\1/p' | head -n 1)"
fi
if [[ -z "${udid}" ]]; then
    echo "error: no booted simulator. Boot one or pass --udid." >&2
    exit 1
fi
echo "simulator: ${udid}"

log="$(mktemp)"
trap 'rm -f "${log}"' EXIT

run_test() {
    local test="$1"
    shift
    xcodebuild test-without-building "$@" \
        -project "${PROJECT}" \
        -scheme "${SCHEME}" \
        -sdk iphonesimulator \
        -destination "platform=iOS Simulator,id=${udid}" \
        -derivedDataPath "${DERIVED_DATA}" \
        -only-testing:"${TEST_CLASS}/${test}" 2>&1 | tee "${log}"
}

# xcodebuild can stop on the result bundle that it is writing itself, before
# the test starts.
collided_with_its_bundle() {
    grep -q 'Existing file at -resultBundlePath' "${log}" &&
        ! grep -q 'Test Case .* started' "${log}"
}

status=0
for test in "${tests[@]}"; do
    echo "=== ${test}"
    xcrun simctl shutdown "${udid}" >/dev/null 2>&1 || true
    sleep 5
    xcrun simctl boot "${udid}" >/dev/null 2>&1
    xcrun simctl bootstatus "${udid}" -b >/dev/null 2>&1
    if [[ "${test}" == testChatManagedVideo ]]; then
        xcrun simctl addmedia "${udid}" "${ROOT}/ios/tests/ThirtySeconds.mp4"
    fi
    xcrun simctl terminate "${udid}" com.shukelabs.leg >/dev/null 2>&1 || true
    sleep 2
    # Xcode rotates Logs/Test before the last test of a shard runs, so the
    # bundle of every test is written to its own directory.
    bundle=""
    set --
    if [[ -n "${FIXTURE_RESULTS:-}" ]]; then
        mkdir -p "${FIXTURE_RESULTS}"
        bundle="${FIXTURE_RESULTS}/${test}.xcresult"
        set -- -resultBundlePath "${bundle}"
    fi
    if run_test "${test}" "$@"; then
        continue
    fi
    if [[ -n "${bundle}" ]] && collided_with_its_bundle; then
        echo "${test} did not start: xcodebuild collided with its result bundle; running it once more"
        rm -rf "${bundle}"
        if run_test "${test}" "$@"; then
            continue
        fi
    fi
    echo "error: ${test} failed" >&2
    status=1
done

if [[ "${status}" -ne 0 ]]; then
    echo "fixture tests failed" >&2
    exit 1
fi
echo "fixture tests passed"
