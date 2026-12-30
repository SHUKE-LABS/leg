#!/usr/bin/env bash
#
# Test android/setup-guest.sh on a desktop host. The commands of Termux are
# stubs, and the archives are small local files whose digests replace the pins.
# android/physical-device-validation.md records the run on a real phone.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/leg-android-test.XXXXXX")"
trap 'rm -rf "${WORK}"' EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; [[ ! -f "${WORK}/out" ]] || cat "${WORK}/out" >&2; exit 1; }

VERSION="$(sed -n 's/^LEG_VERSION=//p' "${ROOT}/android/setup-guest.sh")"
OLD_VERSION=0.56.13 # the last pin without leg-bridge

# The archives the stub curl serves. The "binary" leg holds its version.
mkdir -p "${WORK}/remote" "${WORK}/leg"
echo alpine-image >"${WORK}/remote/alpine-minirootfs-3.20.3-aarch64.tar.gz"
archive() { echo "${WORK}/remote/leg-$1-aarch64-unknown-linux-musl.tar.gz"; }
for name in leg-tui leg-web leg-ui-supervisor; do echo "binary ${name}" >"${WORK}/leg/${name}"; done
echo "leg ${OLD_VERSION}" >"${WORK}/leg/leg"
tar czf "$(archive "${OLD_VERSION}")" -C "${WORK}/leg" .
echo "leg ${VERSION}" >"${WORK}/leg/leg"
echo "binary leg-bridge" >"${WORK}/leg/leg-bridge"
tar czf "$(archive "${VERSION}")" -C "${WORK}/leg" .
digest() { sha256sum "$1" | cut -d ' ' -f 1; }
SETUP="${WORK}/setup-guest.sh"
sed -e "s/^ALPINE_SHA256=.*/ALPINE_SHA256=$(digest "${WORK}"/remote/alpine-*)/" \
    -e "s/^LEG_SHA256=.*/LEG_SHA256=$(digest "$(archive "${VERSION}")")/" \
    "${ROOT}/android/setup-guest.sh" >"${SETUP}"
OLD_SETUP="${WORK}/old-setup-guest.sh"
sed -e "/^LEG_/s/${VERSION}/${OLD_VERSION}/g" -e "s/ leg-bridge >/ >/" \
    -e "s/^LEG_SHA256=.*/LEG_SHA256=$(digest "$(archive "${OLD_VERSION}")")/" "${SETUP}" >"${OLD_SETUP}"

mkdir -p "${WORK}/bin" "${WORK}/late"
stub() { cat >"$1"; chmod +x "$1"; }

stub "${WORK}/bin/uname" <<<'#!/usr/bin/env bash
echo "${STUB_MACHINE:-aarch64}"'

stub "${WORK}/bin/curl" <<<'#!/usr/bin/env bash
echo "curl $*" >>"${STUB_STATE}/calls"
[[ -z "${STUB_OFFLINE:-}" ]] || { echo "curl: (6) Could not resolve host" >&2; exit 6; }
while [[ $# -gt 1 ]]; do [[ "$1" != --output ]] || output="$2"; shift; done
cp "${STUB_REMOTE}/${1##*/}" "${output}"'

# An offline "apt-get update" exits 0 in Termux too, and only the install fails.
stub "${WORK}/bin/apt-get" <<<'#!/usr/bin/env bash
echo "apt-get $*" >>"${STUB_STATE}/calls"
case "$*" in
    update) ;;
    *--simulate*) echo "Inst proot [1.0] (2.0 stable [aarch64])" ;;
    *) [[ -z "${STUB_OFFLINE:-}" ]] || exit 100
       cp "${STUB_LATE}/proot-distro" "${STUB_STATE}/bin/" ;;
esac'

# The guest is a directory: the stub maps the few guest commands of the setup
# onto it.
stub "${WORK}/late/proot-distro" <<<'#!/usr/bin/env bash
set -euo pipefail
echo "proot-distro $*" >>"${STUB_STATE}/calls"
containers="${STUB_STATE}/containers"
root="${containers}/leg-alpine"
case "$1" in
    list) ls "${containers}" ;;
    install) mkdir -p "${root}/etc" "${root}/usr/local/bin"; echo 3.20.3 >"${root}/etc/alpine-release" ;;
    remove) rm -r "${containers:?}/$2" ;;
    login)
        [[ "$2 $3 $4" == "--isolated leg-alpine --" ]] || exit 90
        shift 4
        case "$*" in
            "apk --print-arch") echo aarch64 ;;
            "apk add --no-cache bash") [[ -z "${STUB_OFFLINE:-}" ]] || exit 1; touch "${root}/bash" ;;
            "cat "*) cat "${root}$2" ;;
            "leg --version") cat "${root}/usr/local/bin/leg" ;;
            "bash -lc printf ready") [[ -f "${root}/bash" ]] && printf ready ;;
            "tar "*) tar xzf - -C "${root}/usr/local/bin" ;;
            "sh -c command -v bash") [[ -f "${root}/bash" ]] ;;
            "sh -c command -v leg-bridge") [[ -f "${root}/usr/local/bin/leg-bridge" ]] ;;
            "sh -c "*) sh -c "$(sed "s#/etc/leg-android#${root}/etc/leg-android#g; s#/usr/local/bin#${root}/usr/local/bin#g
                s#/root/.config#${root}/root/.config#g; s#/etc/profile.d#${root}/etc/profile.d#g" <<<"$3")" ;;
            *) echo "unexpected guest command: $*" >&2; exit 91 ;;
        esac ;;
    *) exit 92 ;;
esac'

# begin <case>: a new Termux without PRoot-Distro and without a cache.
begin() {
    CASE="$1"
    STATE="${WORK}/state-$1"
    mkdir -p "${STATE}/bin" "${STATE}/containers/user-guest" "${STATE}/home"
    echo keep >"${STATE}/home/user-file"
    : >"${STATE}/calls"
}

# setup <expected exit> <arguments>: run the script, with the output in out.
setup() {
    local expected="$1" status=0
    shift
    env PATH="${STATE}/bin:${WORK}/bin:${PATH}" HOME="${STATE}/home" PREFIX=/termux TERMUX_VERSION=test \
        STUB_STATE="${STATE}" STUB_REMOTE="${WORK}/remote" STUB_LATE="${WORK}/late" \
        STUB_OFFLINE="${OFFLINE:-}" STUB_MACHINE="${MACHINE:-aarch64}" \
        bash "${SCRIPT:-${SETUP}}" "$@" >"${WORK}/out" 2>&1 || status=$?
    [[ "${status}" == "${expected}" ]] || fail "${CASE}: '$*' exited ${status}, expected ${expected}"
}
prints() { grep -Fq -- "$1" "${WORK}/out" || fail "${CASE}: the output has no '$1'"; }
called() { grep -Eq -- "$1" "${STATE}/calls"; }

begin first-install
setup 0 install
prints "Inst proot [1.0] (2.0"
prints "ok: guest architecture: aarch64"
prints "ok: Alpine image SHA-256"
prints "ok: leg: leg ${VERSION}"
prints "leg-bridge: OK"
prints "ok: bash: ready"

CASE=repeat
: >"${STATE}/calls"
OFFLINE=1 setup 0 install
! called '^(curl|apt-get|proot-distro (install|remove))|apk add|tar ' || fail "a repeat changed something"

CASE=changed-binary
for name in leg-tui leg-bridge; do
    binary="${STATE}/containers/leg-alpine/usr/local/bin/${name}"
    cp "${binary}" "${WORK}/saved"
    echo changed >"${binary}"
    setup 1 verify
    prints "a leg binary changed"
    cp "${WORK}/saved" "${binary}"
done

CASE=pair
guest="${STATE}/containers/leg-alpine"
code="leg1-40123-$(printf 'ab%.0s' {1..32})"
: >"${STATE}/calls"
for wrong in "" "leg1-40123-abcd" "${code}0" "leg2${code#leg1}" "${code};reboot"; do
    setup 1 pair <<<"${wrong}"
    prints "not a pairing code"
done
[[ ! -e "${guest}/root" ]] || fail "a wrong code was written"
setup 0 pair <<<"${code}"
! grep -Fq "has no leg-bridge" "${WORK}/out" || fail "a warning without a reason"
[[ "$(cat "${guest}/root/.config/leg/bridge-pairing")" == "${code}" ]] || fail "the code is not in the guest"
[[ "$(stat -c %a "${guest}/root/.config/leg/bridge-pairing")" == 600 ]] || fail "others can read the code"
grep -Fq "LEG_BRIDGE_HOST_PAIRING=" "${guest}/etc/profile.d/leg-bridge.sh" || fail "a login does not find the code"
! grep -Fq "${code}" "${WORK}/out" "${STATE}/calls" || fail "the code is in the output or in an argument"
setup 0 pair <<<"${code/40123/40124}"
grep -Fq 40124 "${guest}/root/.config/leg/bridge-pairing" || fail "the new code did not replace the old one"
setup 0 unpair
[[ -z "$(find "${guest}/root" "${guest}/etc/profile.d" -type f)" ]] || fail "unpair left the code"

CASE=reset
setup 0 reset
setup 1 pair <<<"${code}"
prints "is not installed"
[[ ! -e "${STATE}/containers/leg-alpine" ]] || fail "reset left the guest"
[[ -d "${STATE}/containers/user-guest" ]] || fail "reset removed another guest"
[[ "$(cat "${STATE}/home/user-file")" == keep ]] || fail "reset changed the Termux home"
[[ "$(find "${STATE}/home/.cache/leg-android" -type f | wc -l)" -eq 2 ]] || fail "reset removed the downloads"
setup 0 reset
prints "there is no leg-alpine guest"
setup 1 verify
prints "is not installed"

begin old-pin
guest="${STATE}/containers/leg-alpine"
SCRIPT="${OLD_SETUP}" setup 0 install
prints "ok: leg: leg ${OLD_VERSION}"
[[ ! -e "${guest}/usr/local/bin/leg-bridge" ]] || fail "the old archive has leg-bridge"
setup 0 pair <<<"${code}"
prints "has no leg-bridge"
mkdir -p "${guest}/root/.local/share/leg"
echo session >"${guest}/root/.local/share/leg/session"
: >"${STATE}/calls"
setup 0 install
prints "ok: leg: leg ${VERSION}"
prints "leg-bridge: OK"
! called 'proot-distro (install|remove)' || fail "the update replaced the guest"
[[ "$(cat "${guest}/root/.local/share/leg/session")" == session ]] || fail "the update lost a session"
[[ "$(cat "${guest}/root/.config/leg/bridge-pairing")" == "${code}" ]] || fail "the update lost the pairing"
setup 0 pair <<<"${code}"
! grep -Fq "has no leg-bridge" "${WORK}/out" || fail "a warning after the update"

begin offline-package
OFFLINE=1 setup 1 install
prints "missing package: proot-distro"

begin offline-artifact
cp "${WORK}/late/proot-distro" "${STATE}/bin/"
OFFLINE=1 setup 1 install
prints "missing artifact: alpine-minirootfs-3.20.3-aarch64.tar.gz"
[[ ! -e "${STATE}/containers/leg-alpine" ]] || fail "a failed download left a guest"

CASE=offline-bash
mkdir -p "${STATE}/home/.cache/leg-android"
cp "${WORK}"/remote/* "${STATE}/home/.cache/leg-android/"
OFFLINE=1 setup 1 install
prints "missing package: bash"
setup 0 install

begin digest-mismatch
cp "${WORK}/late/proot-distro" "${STATE}/bin/"
mkdir -p "${STATE}/home/.cache/leg-android"
echo tampered >"${STATE}/home/.cache/leg-android/alpine-minirootfs-3.20.3-aarch64.tar.gz"
setup 1 install
prints "does not have the pinned SHA-256"
! called 'proot-distro install' || fail "an unverified image was installed"

begin incomplete-guest
cp "${WORK}/late/proot-distro" "${STATE}/bin/"
mkdir "${STATE}/containers/leg-alpine"
setup 1 install
prints "is incomplete or has another image"

begin wrong-device
MACHINE=armv7l setup 1 install
prints "needs an aarch64 device"
setup 2

echo "setup-guest tests passed"
