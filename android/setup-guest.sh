#!/usr/bin/env bash
#
# Set up leg on Android: a pinned Alpine aarch64 guest under Termux and
# PRoot-Distro, with the released aarch64-unknown-linux-musl binaries.
#
#   setup-guest.sh install   create the guest, or finish an interrupted setup
#   setup-guest.sh verify    check the guest against the pins below
#   setup-guest.sh reset     remove the guest, and nothing else
#   setup-guest.sh pair      take the pairing code of the LegHost app from stdin
#   setup-guest.sh unpair    remove the pairing code from the guest
#
# Run it inside Termux, not inside the guest. android/README.md has the guide.

set -euo pipefail

ALPINE_RELEASE=3.20.3
ALPINE_URL="https://dl-cdn.alpinelinux.org/alpine/v3.20/releases/aarch64/alpine-minirootfs-3.20.3-aarch64.tar.gz"
ALPINE_SHA256=041fa34a81788242df9e78fa69b97ab45b8ec47ddbf88864755610414a7bf3de
LEG_VERSION=0.56.13
LEG_URL="https://github.com/SHUKE-LABS/leg/releases/download/v0.56.13/leg-0.56.13-aarch64-unknown-linux-musl.tar.gz"
LEG_SHA256=c5648658130dd3fac8c0e624caa628e0527109c54e6059f989475d2674804df7

CONTAINER=leg-alpine
CACHE_DIR="${HOME:?}/.cache/leg-android"

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# --isolated keeps the Termux home, the shared storage and the Android system
# directories out of the guest, so its tools cannot change them.
guest() { proot-distro login --isolated "${CONTAINER}" -- "$@"; }

guest_exists() {
    local names
    names="$(proot-distro list --quiet)"
    grep -Fqx "${CONTAINER}" <<<"${names}"
}

# The pin recorded in the guest when a step finished, or nothing.
recorded() { guest cat "/etc/leg-android/$1" 2>/dev/null </dev/null || true; }
record() { guest sh -c "mkdir -p /etc/leg-android && echo $2 >/etc/leg-android/$1" </dev/null; }

digest() { sha256sum "$1" | cut -d ' ' -f 1; }

require_termux() {
    [[ -n "${PREFIX:-}" && -n "${TERMUX_VERSION:-}" ]] || die "run this inside Termux"
    [[ "$(uname -m)" == aarch64 ]] || die "this setup needs an aarch64 device, not $(uname -m)"
}

install_proot_distro() {
    if command -v proot-distro >/dev/null; then
        say "PRoot-Distro is installed"
        return
    fi
    apt-get update || true
    # A line "Inst <package> [<old version>] (<new version>" is an upgrade.
    say "Termux packages this step adds or upgrades:"
    apt-get install --simulate --no-install-recommends proot-distro | grep '^Inst ' || true
    # An upgraded package may ask about its configuration file: keep the old one.
    apt-get install --yes --no-install-recommends -o Dpkg::Options::=--force-confold proot-distro \
        && command -v proot-distro >/dev/null \
        || die "missing package: proot-distro could not be installed, see the apt messages above; it needs the network"
}

# fetch <url> <sha256>: leave the verified file in the cache.
fetch() {
    local file="${CACHE_DIR}/${1##*/}"
    if [[ ! -f "${file}" ]]; then
        say "downloading ${1}"
        curl --fail --location --silent --show-error --output "${file}.part" "$1" \
            || die "missing artifact: ${file##*/} is not in ${CACHE_DIR} and the download failed"
        mv "${file}.part" "${file}"
    fi
    if [[ "$(digest "${file}")" != "$2" ]]; then
        die "${file} does not have the pinned SHA-256 $2; delete it and run this again"
    fi
}

install_guest() {
    if guest_exists; then
        [[ "$(recorded alpine)" == "${ALPINE_SHA256}" ]] \
            || die "the guest ${CONTAINER} is incomplete or has another image; run '$0 reset' first"
        say "the Alpine ${ALPINE_RELEASE} guest is installed"
        return
    fi
    fetch "${ALPINE_URL}" "${ALPINE_SHA256}"
    proot-distro install "${CACHE_DIR}/${ALPINE_URL##*/}" --name "${CONTAINER}"
    record alpine "${ALPINE_SHA256}"
}

install_leg() {
    if [[ "$(recorded leg)" == "${LEG_SHA256}" ]]; then
        say "leg ${LEG_VERSION} is installed"
        return
    fi
    fetch "${LEG_URL}" "${LEG_SHA256}"
    guest tar xzof - -C /usr/local/bin <"${CACHE_DIR}/${LEG_URL##*/}"
    guest sh -c 'mkdir -p /etc/leg-android && cd /usr/local/bin \
        && sha256sum leg leg-tui leg-web leg-ui-supervisor >/etc/leg-android/SHA256SUMS' </dev/null
    record leg "${LEG_SHA256}"
}

install_bash() {
    if guest sh -c 'command -v bash' >/dev/null </dev/null; then
        say "bash is installed in the guest"
        return
    fi
    guest apk add --no-cache bash </dev/null \
        || die "missing package: bash could not be installed in the guest, see the apk messages above; it needs the network"
}

# check <what> <expected> <actual>
check() {
    [[ "$3" == "$2" ]] || die "$1: expected '$2', found '$3'"
    say "ok: $1: $3"
}

verify() {
    command -v proot-distro >/dev/null || die "missing package: proot-distro; run '$0 install'"
    guest_exists || die "the guest ${CONTAINER} is not installed; run '$0 install'"
    check "guest architecture" aarch64 "$(guest apk --print-arch </dev/null)"
    check "Alpine release" "${ALPINE_RELEASE}" "$(guest cat /etc/alpine-release </dev/null)"
    check "Alpine image SHA-256" "${ALPINE_SHA256}" "$(recorded alpine)"
    check "leg archive SHA-256" "${LEG_SHA256}" "$(recorded leg)"
    guest sh -c 'cd /usr/local/bin && sha256sum -c /etc/leg-android/SHA256SUMS' </dev/null \
        || die "a leg binary changed after its install"
    check "leg" "leg ${LEG_VERSION}" "$(guest leg --version </dev/null)"
    check "bash" ready "$(guest bash -lc 'printf ready' </dev/null)"
}

reset() {
    command -v proot-distro >/dev/null && guest_exists || { say "there is no ${CONTAINER} guest"; return; }
    proot-distro remove "${CONTAINER}"
    say "removed the guest; the downloads stay in ${CACHE_DIR}"
}

# The code is a secret: it is not an argument, not echoed, and in a file only
# the guest user reads. A login shell of the guest finds it by its variable.
pair() {
    local code
    guest_exists || die "the guest ${CONTAINER} is not installed; run '$0 install'"
    [[ ! -t 0 ]] || printf 'Paste the pairing code of the LegHost app and press Enter: ' >&2
    IFS= read -r -s code || true
    [[ ! -t 0 ]] || say >&2
    [[ "${code}" =~ ^leg1-[0-9]{1,5}-[0-9a-f]{64}$ ]] || die "this is not a pairing code of the LegHost app"
    guest sh -c 'umask 077 && mkdir -p /root/.config/leg /etc/profile.d \
        && cat >/root/.config/leg/bridge-pairing.new \
        && mv /root/.config/leg/bridge-pairing.new /root/.config/leg/bridge-pairing \
        && echo "export LEG_BRIDGE_HOST_PAIRING=/root/.config/leg/bridge-pairing" >/etc/profile.d/leg-bridge.sh' \
        <<<"${code}"
    say "paired; a new login of the guest uses the code"
    guest sh -c 'command -v leg-bridge' >/dev/null </dev/null \
        || say "warning: leg ${LEG_VERSION} has no leg-bridge; android/README.md says how to add it"
}

unpair() {
    guest_exists || die "the guest ${CONTAINER} is not installed"
    guest sh -c 'rm -f /root/.config/leg/bridge-pairing /etc/profile.d/leg-bridge.sh' </dev/null
    say "the guest has no pairing code now; make a new code in the LegHost app to refuse the old one"
}

case "${1:-}" in
    install)
        require_termux
        mkdir -p "${CACHE_DIR}"
        install_proot_distro
        install_guest
        install_leg
        install_bash
        verify
        ;;
    verify | reset | pair | unpair)
        require_termux
        "$1"
        ;;
    *)
        say "usage: $0 install | verify | reset | pair | unpair" >&2
        exit 2
        ;;
esac
