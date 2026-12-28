#!/usr/bin/env bash
#
# Check that an archive or an IPA of LegHost is a candidate for TestFlight.
#
# Every check runs, each failure is one "error:" line, and the exit code is 1
# when there is one. The expected values come from this checkout.
#
# Usage: ios/scripts/inspect-archive.sh --build <number> [--unsigned] <.ipa | .xcarchive | .app>
#        ios/scripts/inspect-archive.sh --print-version

set -euo pipefail

IOS="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROJECT="${IOS}/LegHost.xcodeproj/project.pbxproj"
BUNDLE_ID="com.shukelabs.leg"
IDENTITY="Apple Distribution"
USAGE_KEYS="NSLocalNetworkUsageDescription NSPhotoLibraryUsageDescription"
# What the App Store profile grants every app. LegHost declares nothing else.
ENTITLEMENTS="application-identifier beta-reports-active com.apple.developer.team-identifier get-task-allow"

# The values of one build setting in the configurations of the app target.
app_setting() {
    awk -v name="$1" -v id="PRODUCT_BUNDLE_IDENTIFIER = ${BUNDLE_ID};" '
        /isa = XCBuildConfiguration/ { value = ""; app = 0 }
        $1 == name { value = $3; sub(/;$/, "", value) }
        index($0, id) { app = 1 }
        /^\t\t\};/ { if (app) print value; app = 0 }
    ' "${PROJECT}" | sort -u
}

version="$(app_setting MARKETING_VERSION)"
minimum_ios="$(app_setting IPHONEOS_DEPLOYMENT_TARGET)"
if [[ ! "${version}" =~ ^[0-9]+(\.[0-9]+){1,2}$ || ! "${minimum_ios}" =~ ^[0-9.]+$ ]]; then
    echo "error: the app target has no single MARKETING_VERSION and IPHONEOS_DEPLOYMENT_TARGET" >&2
    exit 2
fi

build=""
unsigned=0
product=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --print-version) echo "${version}"; exit 0 ;;
        --build) build="${2:-}"; shift; [[ $# -eq 0 ]] || shift ;;
        --unsigned) unsigned=1; shift ;;
        -*) echo "error: unknown option $1" >&2; exit 2 ;;
        *) product="$1"; shift ;;
    esac
done
if [[ ! "${build}" =~ ^[1-9][0-9]*$ || ! -e "${product}" ]]; then
    echo "usage: $0 --build <number> [--unsigned] <.ipa | .xcarchive | .app>" >&2
    exit 2
fi

work="$(mktemp -d)"
trap 'rm -rf -- "${work}"' EXIT

case "${product}" in
    *.ipa)
        unzip -q "${product}" -d "${work}/ipa"
        app="${work}/ipa/Payload/LegHost.app"
        ;;
    *.xcarchive) app="${product}/Products/Applications/LegHost.app" ;;
    *) app="${product}" ;;
esac

failed=0
error() {
    echo "error: $*" >&2
    failed=1
}
if [[ ! -f "${app}/Info.plist" || ! -f "${app}/LegHost" ]]; then
    error "no LegHost.app in ${product}"
    exit 1
fi

info() { plutil -extract "$1" raw -o - "${app}/Info.plist" 2>/dev/null || true; }
expect() {
    local what="$1" expected="$2" actual="$3"
    if [[ "${actual}" == "${expected}" ]]; then
        echo "${what}: ${actual}"
    else
        error "${what} is '${actual}', expected '${expected}'"
    fi
}
# The top level keys of a plist, on one line.
plist_keys() {
    plutil -convert xml1 -o - "$1" | awk '
        /<dict>/ { depth++ } /<\/dict>/ { depth-- }
        depth == 1 && match($0, /<key>.*<\/key>/) { print substr($0, RSTART + 5, RLENGTH - 11) }
    ' | sort
}
same_file() {
    if ! cmp -s "${IOS}/$1" "${app}/$2"; then
        error "$2 is missing or differs from ios/$1"
    fi
}

expect "bundle id" "${BUNDLE_ID}" "$(info CFBundleIdentifier)"
expect "version" "${version}" "$(info CFBundleShortVersionString)"
expect "build" "${build}" "$(info CFBundleVersion)"
expect "minimum iOS" "${minimum_ios}" "$(info MinimumOSVersion)"
expect "architectures" "arm64" "$(lipo -archs "${app}/LegHost")"
expect "usage descriptions" "${USAGE_KEYS}" \
    "$(plist_keys "${app}/Info.plist" | grep 'UsageDescription$' | paste -sd ' ' -)"
[[ -f "${app}/Assets.car" ]] || error "the app has no icon catalog"

# Notices, licenses and the privacy texts.
for file in LICENSE LICENSE.IOS THIRD_PARTY_NOTICES.md ALPINE_LICENSES.txt PRIVACY.md; do
    same_file "${file}" "${file}"
done
if [[ -f "${app}/PrivacyInfo.xcprivacy" ]] &&
    plutil -convert xml1 -o "${work}/bundled.plist" "${app}/PrivacyInfo.xcprivacy" &&
    plutil -convert xml1 -o "${work}/source.plist" "${IOS}/LegHost/PrivacyInfo.xcprivacy" &&
    cmp -s "${work}/bundled.plist" "${work}/source.plist"; then
    echo "privacy manifest: bundled"
else
    error "PrivacyInfo.xcprivacy is missing or differs from the source"
fi
guest_notices="${app}/GuestNotices/leg-THIRD_PARTY_NOTICES.txt"
if [[ -f "${guest_notices}" ]] && grep -q '^THIRD-PARTY NOTICES FOR leg iOS guest bundle$' "${guest_notices}"; then
    echo "guest notices: $(grep -c '^Crate: ' "${guest_notices}") crates"
else
    error "the notices of the guest programs are missing"
fi

# The guest: exactly the pinned archives, and the four programs in the bundle.
index=0
: >"${work}/expected"
while name="$(plutil -extract "inputs.${index}.filename" raw -o - "${IOS}/LegHost/PinnedInputs.plist" 2>/dev/null)"; do
    digest="$(plutil -extract "inputs.${index}.sha256" raw -o - "${IOS}/LegHost/PinnedInputs.plist")"
    echo "${name}" >>"${work}/expected"
    if [[ ! -f "${app}/PinnedInputs/${name}" ]]; then
        error "the pinned input ${name} is missing"
    elif [[ "$(shasum -a 256 "${app}/PinnedInputs/${name}" | awk '{print $1}')" != "${digest}" ]]; then
        error "the pinned input ${name} has another digest"
    else
        echo "pinned input: ${name}"
        case "${name}" in leg-*) mkdir "${work}/guest" && tar -xzf "${app}/PinnedInputs/${name}" -C "${work}/guest" ;; esac
    fi
    index=$((index + 1))
done
if [[ "$(find "${app}/PinnedInputs" -type f ! -name .gitkeep -exec basename {} \; | sort)" != "$(sort "${work}/expected")" ]]; then
    error "PinnedInputs holds other files than the pinned ones"
fi
for program in leg leg-tui leg-ui-supervisor leg-bridge; do
    if [[ -f "${work}/guest/${program}" ]] &&
        (cd "${work}/guest" && grep "  ${program}\$" SHA256SUMS | shasum -a 256 -c - >/dev/null 2>&1); then
        echo "guest program: ${program}"
    else
        error "the guest program ${program} is missing or has another digest"
    fi
done

# No test control, credential or key file. Swift keeps a literal of up to 15
# bytes out of the string table, so the scan sees the longer controls; every
# control sits in the same DEBUG block of HostLaunchOptions.
strings -a "${app}/LegHost" >"${work}/strings"
if grep -q -- '-leghost-' "${work}/strings"; then
    error "the binary carries DEBUG launch controls"
fi
credential='sk-ant-[A-Za-z0-9_-]{16}|-----BEGIN [A-Z ]*PRIVATE KEY-----|gh[pousr]_[A-Za-z0-9]{30}|github_pat_|AKIA[0-9A-Z]{16}'
while IFS= read -r file; do
    case "${file}" in
        *.p8 | *.p12 | *.pem | *.key | *.env) error "the app carries the key file ${file#"${app}"/}" ;;
    esac
    if LC_ALL=C grep -aqE -e "${credential}" "${file}"; then
        error "${file#"${app}"/} holds a credential pattern"
    fi
done < <(find "${app}" -type f)

if (( unsigned )); then
    echo "signature: none (unsigned build)"
else
    if ! codesign --verify --strict --deep "${app}" 2>/dev/null; then
        error "the signature does not verify"
    fi
    codesign -dvv "${app}" 2>"${work}/signature" || true
    authority="$(sed -n 's/^Authority=//p' "${work}/signature" | head -n 1)"
    expect "signing identity" "${IDENTITY}" "${authority%%:*}"
    codesign -d --entitlements - --xml "${app}" >"${work}/entitlements.plist" 2>/dev/null || true
    if [[ -s "${work}/entitlements.plist" ]]; then
        extra="$(plist_keys "${work}/entitlements.plist" | grep -vxF "$(tr ' ' '\n' <<<"${ENTITLEMENTS}")" || true)"
        [[ -z "${extra}" ]] || error "unexpected entitlements: $(paste -sd ' ' - <<<"${extra}")"
        echo "entitlements: $(plist_keys "${work}/entitlements.plist" | paste -sd ' ' -)"
        if [[ "$(plutil -extract get-task-allow raw -o - "${work}/entitlements.plist" 2>/dev/null)" == true ]]; then
            error "get-task-allow is on: this is a development signature"
        fi
        case "$(plutil -extract application-identifier raw -o - "${work}/entitlements.plist" 2>/dev/null)" in
            *."${BUNDLE_ID}") ;;
            *) error "the application identifier is not the one of ${BUNDLE_ID}" ;;
        esac
    else
        error "the app has no entitlements"
    fi
    if security cms -D -i "${app}/embedded.mobileprovision" >"${work}/profile.plist" 2>/dev/null; then
        for key in ProvisionedDevices ProvisionsAllDevices; do
            if plutil -extract "${key}" xml1 -o /dev/null "${work}/profile.plist" >/dev/null 2>&1; then
                error "the profile has ${key}: it is not an App Store profile"
            fi
        done
        echo "profile expires: $(plutil -extract ExpirationDate raw -o - "${work}/profile.plist")"
    else
        error "the app has no readable provisioning profile"
    fi
fi

if (( failed )); then
    echo "inspection failed" >&2
    exit 1
fi
echo "inspection passed"
