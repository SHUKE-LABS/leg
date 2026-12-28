#!/usr/bin/env bash
#
# Check that the inspection refuses a damaged candidate: each case changes one
# thing in a copy of an app that passes, and expects the error for it.
#
# Usage: ios/tests/run-archive-inspection-tests.sh --build <number> [--unsigned] <.ipa | .xcarchive>

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
INSPECT="${ROOT}/ios/scripts/inspect-archive.sh"
options=("${@:1:$#-1}")
product="${!#}"

work="$(mktemp -d)"
trap 'rm -rf -- "${work}"' EXIT
case "${product}" in
    *.ipa) unzip -q "${product}" -d "${work}/source"; source="${work}/source/Payload/LegHost.app" ;;
    *) source="${product}/Products/Applications/LegHost.app" ;;
esac

"${INSPECT}" "${options[@]}" "${source}" >/dev/null || { echo "error: the source does not pass" >&2; exit 1; }

failed=0
case_fails() {
    local name="$1" message="$2"
    shift 2
    rm -rf "${work}/LegHost.app"
    cp -R "${source}" "${work}/LegHost.app"
    (cd "${work}/LegHost.app" && "$@")
    if "${INSPECT}" "${options[@]}" "${work}/LegHost.app" >"${work}/out" 2>&1; then
        echo "FAIL ${name}: the inspection passed"; failed=1
    elif ! grep -qF "error: ${message}" "${work}/out"; then
        echo "FAIL ${name}: no error '${message}'"; cat "${work}/out"; failed=1
    else
        echo "ok ${name}"
    fi
}

add_entitlement() {
    codesign -d --entitlements - --xml . >"${work}/entitlements.plist" 2>/dev/null || true
    [[ -s "${work}/entitlements.plist" ]] || return 1
    plutil -insert aps-environment -string production "${work}/entitlements.plist"
    codesign --force --sign - --entitlements "${work}/entitlements.plist" . 2>/dev/null
}
write_key() { printf -- '-----BEGIN %s KEY-----\n' PRIVATE >note.txt; }
add_control() { printf '\0-leghost-program\0' >>LegHost; }
corrupt_guest() { printf x >>"$(ls PinnedInputs/leg-*)"; }

case_fails "wrong build" "build is" plutil -replace CFBundleVersion -string 1 Info.plist
case_fails "wrong version" "version is" plutil -replace CFBundleShortVersionString -string 9.9.9 Info.plist
case_fails "extra usage description" "usage descriptions is" plutil -insert NSCameraUsageDescription -string x Info.plist
case_fails "missing privacy manifest" "PrivacyInfo.xcprivacy" rm PrivacyInfo.xcprivacy
case_fails "missing notices" "THIRD_PARTY_NOTICES.md" rm THIRD_PARTY_NOTICES.md
case_fails "missing guest notices" "the notices of the guest programs" rm -r GuestNotices
case_fails "corrupt guest bundle" "the pinned input leg-" corrupt_guest
case_fails "key in a file" "note.txt holds a credential" write_key
case_fails "DEBUG control" "the binary carries DEBUG" add_control
if [[ " ${options[*]} " != *" --unsigned "* ]]; then
    case_fails "extra entitlement" "unexpected entitlements: aps-environment" add_entitlement
fi
exit "${failed}"
