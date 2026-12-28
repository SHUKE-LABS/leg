#!/usr/bin/env bash
#
# Archive, export and inspect a TestFlight candidate of LegHost, and upload it
# when asked. See ios/RELEASE.md.
#
# The checkout has to be clean and complete: the build number is the commit
# count of HEAD. The signing inputs come from the environment or the options
# and are replaced by a placeholder in everything the script prints or logs.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PROJECT="${ROOT}/ios/LegHost.xcodeproj"
NOTICES="${ROOT}/ios/resources/GuestNotices/leg-THIRD_PARTY_NOTICES.txt"
PINS="${ROOT}/ios/LegHost/PinnedInputs.plist"

usage() {
    cat <<'USAGE'
Usage: ios/scripts/archive-release.sh [options]

  --output DIR        New directory for the results (default: build/release)
  --team ID           Apple team ID (LEGHOST_TEAM_ID)
  --profile NAME      App Store provisioning profile (LEGHOST_PROFILE)
  --identity NAME     Signing identity (LEGHOST_IDENTITY, default: Apple Distribution)
  --keychain PATH     Unlocked keychain with the identity (LEGHOST_KEYCHAIN, optional)
  --upload            Upload the inspected IPA to App Store Connect
  --unsigned          Archive and inspect without signing; no IPA, no upload
  --help              Show this help

--upload reads LEGHOST_ASC_KEY_ID and LEGHOST_ASC_ISSUER_ID. altool finds
AuthKey_<key id>.p8 in ~/.appstoreconnect/private_keys.
USAGE
}

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 2
}

output="${ROOT}/build/release"
team="${LEGHOST_TEAM_ID:-}"
profile="${LEGHOST_PROFILE:-}"
identity="${LEGHOST_IDENTITY:-Apple Distribution}"
keychain="${LEGHOST_KEYCHAIN:-}"
asc_key="${LEGHOST_ASC_KEY_ID:-}"
asc_issuer="${LEGHOST_ASC_ISSUER_ID:-}"
upload=0
unsigned=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --output | --team | --profile | --identity | --keychain)
            [[ $# -ge 2 && -n "$2" ]] || fail "$1 needs a value"
            case "$1" in
                --output) output="$2" ;;
                --team) team="$2" ;;
                --profile) profile="$2" ;;
                --identity) identity="$2" ;;
                --keychain) keychain="$2" ;;
            esac
            shift 2
            ;;
        --upload) upload=1; shift ;;
        --unsigned) unsigned=1; shift ;;
        --help | -h) usage; exit 0 ;;
        *) fail "unknown option $1" ;;
    esac
done

if (( unsigned )); then
    (( ! upload )) || fail "--upload needs a signed archive"
else
    [[ "${team}" =~ ^[A-Z0-9]{10}$ ]] || fail "a signed archive needs a ten character team ID (--team or LEGHOST_TEAM_ID)"
    [[ -n "${profile}" ]] || fail "a signed archive needs an App Store profile (--profile or LEGHOST_PROFILE)"
    [[ "${profile}${identity}" != *[\<\>\&]* ]] || fail "the profile and the identity cannot hold <, > or &"
fi
if (( upload )); then
    [[ "${asc_key}" =~ ^[A-Z0-9]+$ ]] || fail "--upload needs LEGHOST_ASC_KEY_ID"
    [[ "${asc_issuer}" =~ ^[0-9a-fA-F-]{36}$ ]] || fail "--upload needs LEGHOST_ASC_ISSUER_ID"
fi

[[ "$(git -C "${ROOT}" rev-parse --is-shallow-repository)" == false ]] ||
    fail "the checkout is shallow, so the build number is unknown; run git fetch --unshallow"
[[ -z "$(git -C "${ROOT}" status --porcelain)" ]] ||
    fail "the checkout has changes; release from a clean commit"
commit="$(git -C "${ROOT}" rev-parse HEAD)"
build="$(git -C "${ROOT}" rev-list --count HEAD)"

[[ "${output}" == /* ]] || output="${PWD}/${output}"
[[ ! -e "${output}" ]] || fail "${output} exists; move it away or pass another --output"

export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"
for tool in xcodebuild plutil cargo node; do
    command -v "${tool}" >/dev/null 2>&1 || fail "${tool} is required"
done
version="$("${ROOT}/ios/scripts/inspect-archive.sh" --print-version)"

work="$(mktemp -d)"
trap 'rm -rf -- "${work}"' EXIT
mkdir -p "${output}"

# Reads stdin and replaces the values that name the account.
redact() {
    local expression=()
    local value
    for value in "${team}" "${asc_key}" "${asc_issuer}"; do
        [[ -z "${value}" ]] || expression+=(-e "s/${value}/<redacted>/g")
    done
    sed -e '' ${expression[@]+"${expression[@]}"}
}

# A step runs in a condition, where errexit is off, so a step that is a
# function chains its commands.
#
# Runs a step with its output in a log, and shows the end of it on a failure.
step() {
    local name="$1" log="${output}/$1.log" status=0
    shift
    printf '==> %s\n' "${name}"
    "$@" 2>&1 | redact >"${log}" || status=$?
    if (( status )); then
        tail -n 40 "${log}" >&2
        printf 'error: %s failed (%d); see %s\n' "${name}" "${status}" "${log}" >&2
        exit 1
    fi
}

# The notices of the crates in the guest programs, from the pinned release.
generate_notices() {
    local tag target
    tag="v$(plutil -extract compatibility.leg_version raw -o - "${PINS}")" &&
        target="$(plutil -extract compatibility.target raw -o - "${PINS}")" || return 1
    git -C "${ROOT}" rev-parse --verify --quiet "${tag}^{commit}" || {
        echo "the tag ${tag} of the pinned guest is not in this clone; run git fetch --tags"
        return 1
    }
    mkdir "${work}/guest" &&
        git -C "${ROOT}" archive "${tag}" | tar -x -C "${work}/guest" &&
        bash "${ROOT}/scripts/release.sh" ish-mobile-notices "${target}" "${work}/guest" >"${work}/notices" &&
        mv "${work}/notices" "${NOTICES}"
}

write_export_options() {
    cat >"${work}/ExportOptions.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>method</key>
    <string>app-store-connect</string>
    <key>destination</key>
    <string>export</string>
    <key>signingStyle</key>
    <string>manual</string>
    <key>signingCertificate</key>
    <string>${identity}</string>
    <key>teamID</key>
    <string>${team}</string>
    <key>provisioningProfiles</key>
    <dict>
        <key>com.shukelabs.leg</key>
        <string>${profile}</string>
    </dict>
    <key>manageAppVersionAndBuildNumber</key>
    <false/>
</dict>
</plist>
PLIST
}

printf 'leg for iOS %s (%s), commit %s\n' "${version}" "${build}" "${commit}"

step notices generate_notices

archive="${output}/LegHost.xcarchive"
settings=(CURRENT_PROJECT_VERSION="${build}")
if (( unsigned )); then
    settings+=(CODE_SIGNING_ALLOWED=NO)
else
    settings+=(CODE_SIGN_STYLE=Manual CODE_SIGN_IDENTITY="${identity}"
        DEVELOPMENT_TEAM="${team}" PROVISIONING_PROFILE_SPECIFIER="${profile}")
    [[ -z "${keychain}" ]] || settings+=(OTHER_CODE_SIGN_FLAGS="--keychain ${keychain}")
fi
step archive xcodebuild archive -project "${PROJECT}" -scheme LegHost -configuration Release \
    -destination generic/platform=iOS -archivePath "${archive}" \
    -derivedDataPath "${work}/dd" "${settings[@]}"

product="${archive}"
inspect=(--build "${build}")
if (( unsigned )); then
    inspect+=(--unsigned)
else
    write_export_options
    step export xcodebuild -exportArchive -archivePath "${archive}" \
        -exportPath "${work}/export" -exportOptionsPlist "${work}/ExportOptions.plist"
    product="${output}/LegHost-${version}-${build}.ipa"
    mv "${work}/export/LegHost.ipa" "${product}"
fi

echo '==> inspect'
{
    printf 'commit: %s\n' "${commit}"
    xcodebuild -version | paste -sd ' ' - | sed 's/^/toolchain: /'
    "${ROOT}/ios/scripts/inspect-archive.sh" "${inspect[@]}" "${product}"
    if (( ! unsigned )); then
        printf 'ipa sha256: %s\n' "$(shasum -a 256 "${product}" | awk '{print $1}')"
    fi
} | redact | tee "${output}/build-record.txt"

if (( upload )); then
    step upload xcrun altool --upload-package "${product}" \
        --api-key "${asc_key}" --api-issuer "${asc_issuer}"
    printf 'uploaded: %s (%s)\n' "${version}" "${build}" | tee -a "${output}/build-record.txt"
fi
printf 'results: %s\n' "${output}"
