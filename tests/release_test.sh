#!/usr/bin/env bash
# Focused tests for scripts/release.sh.

set -euo pipefail
export BASH_ENV=/dev/null

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=../scripts/release.sh
source "${ROOT}/scripts/release.sh"

fail() {
    printf 'FAIL: %s\n' "${1}" >&2
    return 1
}

assert_eq() {
    local expected="${1}" actual="${2}" message="${3:-values differ}"
    [[ "${expected}" == "${actual}" ]] || \
        fail "${message}: expected '${expected}', got '${actual}'"
}

assert_rc_nonzero() {
    local status="${1}"
    (( status != 0 )) || fail "expected a non-zero status"
}

make_fixture() {
    local repo="${1}" version="${2:-0.1.0}"

    printf '%s\n' \
        '[package]' \
        'name = "leg"' \
        "version = \"${version}\"" \
        >"${repo}/Cargo.toml"
    printf '%s\n' \
        'version = 4' \
        '' \
        '[[package]]' \
        'name = "leg"' \
        "version = \"${version}\"" \
        'dependencies = []' \
        >"${repo}/Cargo.lock"
}

make_git_fixture() {
    local repo="${1}" subject="${2:-chore: release baseline}"
    local date="${3:-2026-01-01}" version="${4:-0.1.0}"

    make_fixture "${repo}" "${version}"
    git -C "${repo}" init -q
    git -C "${repo}" config user.email "release-test@leg.local"
    git -C "${repo}" config user.name "leg release test"
    git -C "${repo}" add Cargo.toml Cargo.lock
    GIT_AUTHOR_DATE="${date}T12:00:00+0000" GIT_COMMITTER_DATE="${date}T12:00:00+0000" \
        git -C "${repo}" commit -q -m "${subject}"
}

make_release_remote() {
    local remote="${1}"

    git init -q --bare "${remote}"
    git -C "${remote}" symbolic-ref HEAD refs/heads/main
}

changelog_commit() {
    local repo="${1}" date="${2}" subject="${3}"

    printf '%s\n' "${subject}" >>"${repo}/log.txt"
    git -C "${repo}" add log.txt
    GIT_AUTHOR_DATE="${date}T12:00:00+0000" GIT_COMMITTER_DATE="${date}T12:00:00+0000" \
        git -C "${repo}" commit -q -m "${subject}"
}

changelog_tag() {
    local repo="${1}" date="${2}" tag="${3}"

    GIT_COMMITTER_DATE="${date}T12:00:00+0000" git -C "${repo}" tag -f "${tag}" >/dev/null
}

make_changelog_fixture() {
    local repo="${1}"

    make_git_fixture "${repo}" "chore: release baseline" "2026-01-01"
    changelog_tag "${repo}" 2026-01-01 v0.1.0

    changelog_commit "${repo}" 2026-02-01 "docs: describe the first feature"
    changelog_commit "${repo}" 2026-02-01 "feat: add the first feature"
    changelog_commit "${repo}" 2026-02-01 "feat: add the second feature"
    changelog_commit "${repo}" 2026-02-01 "chore(release): v0.2.0 [skip ci]"
    changelog_tag "${repo}" 2026-02-01 v0.2.0
    changelog_commit "${repo}" 2026-02-01 "unconventional subject line"
    changelog_commit "${repo}" 2026-02-01 "perf: speed up the first feature"
    changelog_commit "${repo}" 2026-02-01 "fix: correct the first feature"
    changelog_commit "${repo}" 2026-02-01 "refactor: tidy the first feature"
    changelog_commit "${repo}" 2026-02-01 "docs: regenerate changelog [skip ci]"
    changelog_tag "${repo}" 2026-02-01 v0.2.1

    changelog_commit "${repo}" 2026-03-05 "fix: adjust after the release"
    changelog_tag "${repo}" 2026-03-05 v0.2.2
}

make_npm_archive_fixture() {
    local repo="${1}" version="${2}" package_key target _npm_os _npm_cpu archive binary
    local archive_dir staging archive_path source_windows archive_windows name suffix
    local -a binaries=() names=()

    archive_dir="${repo}/dist"
    mkdir -p "${archive_dir}"
    while IFS='|' read -r package_key target _npm_os _npm_cpu archive binary; do
        staging="${repo}/staging-${package_key}"
        mkdir -p "${staging}"
        suffix="${binary#leg}"
        binaries=()
        names=(leg leg-tui leg-web leg-ui-supervisor)
        # The arm64 archive also has the bridge of the Android guest; npm leaves it out.
        [[ "${target}" != aarch64-unknown-linux-musl ]] || names+=(leg-bridge)
        for name in "${names[@]}"; do
            binaries+=("${name}${suffix}")
            if [[ -z "${suffix}" ]]; then
                # shellcheck disable=SC2016 # $1 belongs to the generated fixture.
                printf '#!/bin/sh\ntest "$1" = "--version" || exit 9\nprintf "%s %s\\n"\n' \
                    "${name}" "${version}" >"${staging}/${name}"
                chmod +x "${staging}/${name}"
            else
                printf 'fake windows %s %s\n' "${name}" "${version}" >"${staging}/${name}${suffix}"
            fi
        done
        archive_path="${archive_dir}/leg-${version}-${target}.${archive}"
        case "${archive}" in
            tar.gz)
                tar -C "${staging}" -czf "${archive_path}" "${binaries[@]}"
                ;;
            zip)
                if command -v zip >/dev/null 2>&1; then
                    (cd "${staging}" && zip -q "${archive_path}" "${binaries[@]}")
                elif command -v powershell.exe >/dev/null 2>&1 && command -v cygpath >/dev/null 2>&1; then
                    source_windows="$(cygpath -w "${staging}")"
                    archive_windows="$(cygpath -w "${archive_path}")"
                    powershell.exe -NoProfile -NonInteractive -Command \
                        "\$files = Get-ChildItem -LiteralPath '${source_windows}' -File; Compress-Archive -LiteralPath \$files.FullName -DestinationPath '${archive_windows}' -Force"
                else
                    printf 'npm archive fixture requires zip or PowerShell Compress-Archive\n' >&2
                    return 1
                fi
                ;;
        esac
        rm -rf "${staging}"
    done < <(release_npm_platform_rows)
}

link_npm_shim_node_modules() {
    local repo="${1}" package_key

    mkdir -p "${repo}/npm-packages/leg/node_modules/@shukelabs"
    for package_key in linux-x64 linux-arm64 linux-arm darwin-x64 darwin-arm64 win32-x64; do
        mkdir -p "${repo}/npm-packages/leg/node_modules/@shukelabs/leg-${package_key}/bin"
        cp "${repo}/npm-packages/leg-${package_key}/package.json" \
            "${repo}/npm-packages/leg/node_modules/@shukelabs/leg-${package_key}/package.json"
        cp "${repo}/npm-packages/leg-${package_key}/bin/"* \
            "${repo}/npm-packages/leg/node_modules/@shukelabs/leg-${package_key}/bin/"
    done
}

make_npm_publish_tarballs_fixture() {
    local repo="${1}" version="${2}" package_key _target _os _cpu _archive _binary

    mkdir -p "${repo}/npm-tarballs"
    while IFS='|' read -r package_key _target _os _cpu _archive _binary; do
        : >"${repo}/npm-tarballs/shukelabs-leg-${package_key}-${version}.tgz"
    done < <(release_npm_platform_rows)
    : >"${repo}/npm-tarballs/shukelabs-leg-${version}.tgz"
}

make_fake_npm_registry() {
    local repo="${1}" bin="${1}/bin" state="${1}/state"

    mkdir -p "${bin}" "${state}"
    printf '%s\n' \
        '#!/usr/bin/env bash' \
        'set -euo pipefail' \
        'state_dir="${FAKE_REGISTRY_STATE:?}"' \
        'url="${@: -1}"' \
        'version="${url##*/}"' \
        'path="${url#https://fake.registry/}"' \
        'package="${path%/${version}}"' \
        'key="${package//\//_}"' \
        'printf "%s\\n" "${package}" >>"${state_dir}/requests.log"' \
        'if [[ "${package}" == "${FAKE_REGISTRY_ERROR_ONCE_PACKAGE:-}" && -f "${state_dir}/${key}.published" && ! -f "${state_dir}/${key}.http-error-seen" ]]; then' \
        '    : >"${state_dir}/${key}.http-error-seen"' \
        '    printf "500"' \
        '    exit 0' \
        'fi' \
        'if [[ "${package}" == "${FAKE_REGISTRY_ERROR_PACKAGE:-}" ]]; then' \
        '    printf "500"' \
        '    exit 0' \
        'fi' \
        'if [[ -n "${FAKE_REGISTRY_NEVER_PACKAGE:-}" && "${package}" == "${FAKE_REGISTRY_NEVER_PACKAGE}" ]]; then' \
        '    printf "404"' \
        '    exit 0' \
        'fi' \
        'if [[ -n "${FAKE_REGISTRY_AVAILABLE_FILE:-}" && -f "${FAKE_REGISTRY_AVAILABLE_FILE}" ]] && grep -Fqx "${package}|${version}" "${FAKE_REGISTRY_AVAILABLE_FILE}"; then' \
        '    printf "200"' \
        '    exit 0' \
        'fi' \
        'if [[ ! -f "${state_dir}/${key}.published" ]]; then' \
        '    printf "404"' \
        '    exit 0' \
        'fi' \
        'if [[ "${package}" == "${FAKE_REGISTRY_DELAY_PACKAGE:-}" && ! -f "${state_dir}/${key}.visible" ]]; then' \
        '    : >"${state_dir}/${key}.visible"' \
        '    printf "404"' \
        '    exit 0' \
        'fi' \
        'printf "200"' \
        >"${bin}/curl"
    chmod +x "${bin}/curl"

    printf '%s\n' \
        '#!/usr/bin/env bash' \
        'set -euo pipefail' \
        'state_dir="${FAKE_REGISTRY_STATE:?}"' \
        'printf "%s\\n" "$*" >>"${state_dir}/npm-commands.log"' \
        'if [[ "${1:-}" == view ]]; then' \
        '    latest="${FAKE_NPM_LATEST_VERSION:?}"' \
        '    [[ ! -f "${state_dir}/npm-latest" ]] || latest="$(<"${state_dir}/npm-latest")"' \
        '    printf "%s\\n" "${latest}"' \
        '    exit 0' \
        'fi' \
        'if [[ "${1:-}" == dist-tag ]]; then' \
        '    printf "%s\\n" "$*" >>"${state_dir}/dist-tag.log"' \
        '    spec="${3:?}"' \
        '    printf "%s\\n" "${spec##*@}" >"${state_dir}/npm-latest"' \
        '    exit 0' \
        'fi' \
        'version="${FAKE_REGISTRY_VERSION:?}"' \
        'tarball="${@: -1}"' \
        'case "${tarball}" in /*|./*|../*) ;; *) printf "ambiguous tarball path: %s\\n" "${tarball}" >&2; exit 64 ;; esac' \
        'name="${tarball##*/}"' \
        'printf "%s\\n" "${name}" >>"${state_dir}/publish.log"' \
        'if [[ "${name}" == "shukelabs-leg-${version}.tgz" ]]; then' \
        '    package="@shukelabs/leg"' \
        'else' \
        '    package_key="${name#shukelabs-leg-}"' \
        '    package_key="${package_key%-${version}.tgz}"' \
        '    package="@shukelabs/leg-${package_key}"' \
        'fi' \
        'key="${package//\//_}"' \
        ': >"${state_dir}/${key}.published"' \
        >"${bin}/npm"
    chmod +x "${bin}/npm"
}

make_fake_registry_available() {
    local file="${1}" version package_key
    shift

    : >"${file}"
    for version in "$@"; do
        printf '@shukelabs/leg|%s\n' "${version}" >>"${file}"
        while IFS='|' read -r package_key _target _os _cpu _archive _binary; do
            printf '@shukelabs/leg-%s|%s\n' "${package_key}" "${version}" >>"${file}"
        done < <(release_npm_platform_rows)
    done
}

make_fake_github_cli() {
    local repo="${1}" bin="${1}/bin"

    mkdir -p "${bin}"
    printf '%s\n' \
        '#!/usr/bin/env bash' \
        'set -euo pipefail' \
        'printf "%s\\n" "$*" >>"${FAKE_GH_LOG:?}"' \
        '[[ "${1:-}" == api ]] || exit 0' \
        'if [[ "${FAKE_GH_MODE:?}" == published && "$*" == *"/releases/tags/"* ]]; then' \
        '    printf "HTTP/2 200 OK\\n\\n{}\\n"' \
        '    exit 0' \
        'fi' \
        'if [[ "${FAKE_GH_MODE}" == error && "$*" == *"/releases/tags/"* ]]; then' \
        '    printf "HTTP/2 500 Internal Server Error\\n\\n{}\\n"' \
        '    exit 1' \
        'fi' \
        'if [[ "${FAKE_GH_MODE}" == draft && "$*" == *"/releases/tags/"* ]]; then' \
        '    printf "HTTP/2 404 Not Found\\n\\n{}\\n"' \
        '    exit 1' \
        'fi' \
        'if [[ "${FAKE_GH_MODE}" == draft && "$*" == *"--method DELETE"* ]]; then' \
        '    exit 0' \
        'fi' \
        'if [[ "${FAKE_GH_MODE}" == draft && "$*" == *"/releases?per_page=100"* ]]; then' \
        '    printf "42\\n"' \
        '    exit 0' \
        'fi' \
        'exit 1' \
        >"${bin}/gh"
    chmod +x "${bin}/gh"
}

make_fake_promotion_github_cli() {
    local repo="${1}" bin="${1}/bin"

    mkdir -p "${bin}"
    printf '%s\n' \
        '#!/usr/bin/env bash' \
        'set -euo pipefail' \
        'printf "%s\\n" "$*" >>"${FAKE_GH_LOG:?}"' \
        'if [[ "${1:-}" == release && "${2:-}" == edit ]]; then' \
        '    [[ -z "${FAKE_GH_STATE:-}" ]] || printf "%s\\n" "${2:?}" >"${FAKE_GH_STATE}"' \
        '    exit 0' \
        'fi' \
        '[[ "${1:-}" == api ]] || exit 0' \
        'if [[ "$*" == *"/releases/latest"* ]]; then' \
        '    if [[ -n "${FAKE_GH_LATEST_ERROR:-}" ]]; then' \
        '        printf "HTTP/2 500 Internal Server Error\\r\\n\\r\\n{}\\r\\n"' \
        '        exit 1' \
        '    fi' \
        '    latest="${FAKE_GH_LATEST_TAG:-}"' \
        '    [[ -z "${FAKE_GH_STATE:-}" || ! -f "${FAKE_GH_STATE}" ]] || latest="$(<"${FAKE_GH_STATE}")"' \
        '    if [[ -z "${latest}" ]]; then' \
        '        printf "HTTP/2 404 Not Found\\r\\n\\r\\n{}\\r\\n"' \
        '        exit 1' \
        '    fi' \
        '    printf "HTTP/2 200 OK\\r\\n\\r\\n"' \
        '    printf "%s\\r\\n" "{\"tag_name\":\"${latest}\"}"' \
        '    exit 0' \
        'fi' \
        'if [[ "$*" == *"/releases?per_page=100"* ]]; then' \
        '    echo "${FAKE_GH_RELEASE_TAGS:?}"' \
        '    exit 0' \
        'fi' \
        'exit 1' \
        >"${bin}/gh"
    chmod +x "${bin}/gh"
}

# A minimal ELF header: magic, EI_CLASS, EI_DATA, EI_VERSION, EI_OSABI, eight
# padding bytes, e_type, and the little-endian e_machine.
make_elf_fixture() {
    local path="${1}" elf_class="${2:-1}" machine="${3:-3}"

    {
        printf '\177ELF'
        case "${elf_class}" in
            2) printf '\002' ;;
            *) printf '\001' ;;
        esac
        printf '\001\001\000'
        printf '\000\000\000\000\000\000\000\000'
        printf '\000\000'
        case "${machine}" in
            62) printf '\076' ;;
            *) printf '\003' ;;
        esac
        printf '\000'
    } >"${path}"
}

make_ish_binary_fixture() {
    local dir="${1}" name="${2}"

    make_elf_fixture "${dir}/${name}" 1 3
    printf 'leg %s fixture payload\n' "${name}" >>"${dir}/${name}"
}

test_ish_bundle_is_reproducible_and_verified() (
    set -euo pipefail
    local repo version archive second entries manifest name
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.40.0"

    mkdir -p "${repo}/binaries"
    for name in leg leg-tui leg-web leg-ui-supervisor; do
        make_ish_binary_fixture "${repo}/binaries" "${name}"
    done

    archive="${repo}/leg-${version}-i686-unknown-linux-musl.tar.gz"
    release_ish_bundle "${version}" "${repo}/binaries" "${archive}"
    release_ish_verify_archive "${archive}" "${version}"

    entries="$(tar -tzf "${archive}" | LC_ALL=C sort)"
    assert_eq "SHA256SUMS
ish-compatibility-v1.json
leg
leg-tui
leg-ui-supervisor
leg-web" "${entries}" \
        "the iSH archive carries the four binaries, the manifest, and SHA256SUMS"

    second="${repo}/second.tar.gz"
    release_ish_bundle "${version}" "${repo}/binaries" "${second}"
    assert_eq "$(release_sha256_sum -- "${archive}" | cut -d' ' -f1)" \
        "$(release_sha256_sum -- "${second}" | cut -d' ' -f1)" \
        "the iSH archive is byte-for-byte reproducible"

    mkdir "${repo}/unpacked"
    tar -xzf "${archive}" -C "${repo}/unpacked"
    manifest="${repo}/unpacked/ish-compatibility-v1.json"
    assert_eq "i686-unknown-linux-musl" \
        "$(node -e 'console.log(require(process.argv[1]).target)' "${manifest}")" \
        "the manifest records the iSH target"
    assert_eq "alpine:3.20.3" \
        "$(node -e 'console.log(require(process.argv[1]).alpine_image)' "${manifest}")" \
        "the manifest pins the Alpine image"
    assert_eq "linux/386" \
        "$(node -e 'console.log(require(process.argv[1]).docker_platform)' "${manifest}")" \
        "the manifest records the container platform"
    assert_eq "leg leg-tui leg-web leg-ui-supervisor" \
        "$(node -e 'console.log(require(process.argv[1]).binaries.map((b) => b.name).join(" "))' "${manifest}")" \
        "the manifest lists the four shipped binaries"
    assert_eq "leg --version leg-tui --version leg-web --version leg-ui-supervisor --version" \
        "$(node -e 'console.log(require(process.argv[1]).binaries.map((b) => b.version_command).join(" "))' "${manifest}")" \
        "the manifest records the exact version command for every binary"
)

test_ish_bundle_rejects_wrong_binaries() (
    set -euo pipefail
    local repo version archive status output name
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.40.0"

    mkdir -p "${repo}/binaries"
    for name in leg leg-tui leg-web leg-ui-supervisor; do
        make_ish_binary_fixture "${repo}/binaries" "${name}"
    done
    archive="${repo}/leg-${version}-i686-unknown-linux-musl.tar.gz"

    rm "${repo}/binaries/leg-web"
    status=0
    output="$(release_ish_bundle "${version}" "${repo}/binaries" "${archive}" 2>&1)" || status="$?"
    assert_rc_nonzero "${status}"
    [[ "${output}" == *"iSH binary 'leg-web' missing"* ]] || \
        fail "the bundle must name the missing binary: ${output}"
    assert_eq "" "$(find "${repo}" -maxdepth 1 -name '*.tar.gz' -print)" \
        "a rejected bundle leaves no archive behind"

    make_ish_binary_fixture "${repo}/binaries" leg-web
    make_elf_fixture "${repo}/binaries/leg" 2 62
    status=0
    output="$(release_ish_bundle "${version}" "${repo}/binaries" "${archive}" 2>&1)" || status="$?"
    assert_rc_nonzero "${status}"
    [[ "${output}" == *"is not an ELF32 executable"* ]] || \
        fail "the bundle must reject a non-ELF32 binary: ${output}"
    assert_eq "" "$(find "${repo}" -maxdepth 1 -name '*.tar.gz' -print)" \
        "a rejected bundle leaves no archive behind"

    make_ish_binary_fixture "${repo}/binaries" leg
    release_ish_bundle "${version}" "${repo}/binaries" "${archive}"
    mkdir "${repo}/unpacked"
    tar -xzf "${archive}" -C "${repo}/unpacked"
    node - "${repo}/unpacked/ish-compatibility-v1.json" <<'NODE'
const fs = require('node:fs');
const path = process.argv[2];
const manifest = JSON.parse(fs.readFileSync(path, 'utf8'));
manifest.target = 'x86_64-unknown-linux-musl';
fs.writeFileSync(path, `${JSON.stringify(manifest, null, 2)}\n`);
NODE
    # Keep the inner checksums consistent so only the manifest target is wrong.
    release_ish_write_checksums "${repo}/unpacked"
    status=0
    release_ish_verify_bundle "${repo}/unpacked" "${version}" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

# The mobile fixture starts from every binary the i686 build produces, so the
# mobile bundle takes all five and the generic one leaves leg-bridge out.
make_ish_mobile_fixture() {
    local repo="${1}" version="${2}" name

    mkdir -p "${repo}/binaries"
    for name in leg leg-tui leg-web leg-ui-supervisor leg-bridge; do
        make_ish_binary_fixture "${repo}/binaries" "${name}"
    done
    release_ish_bundle "${version}" "${repo}/binaries" "${repo}/mobile.tar.gz" ios-mobile
    mkdir "${repo}/good"
    tar -xzf "${repo}/mobile.tar.gz" -C "${repo}/good"
}

# Runs a node edit against the manifest of an unpacked bundle; the script
# sees the parsed manifest as `manifest`.
edit_ish_manifest() {
    local bundle_dir="${1}" script="${2}"

    node - "${bundle_dir}/ish-compatibility-v1.json" "${script}" <<'NODE'
const fs = require('node:fs');
const [, , path, script] = process.argv;
const manifest = JSON.parse(fs.readFileSync(path, 'utf8'));
new Function('manifest', script)(manifest);
fs.writeFileSync(path, `${JSON.stringify(manifest, null, 2)}\n`);
NODE
}

# Copies the good bundle, applies one mutation in it, and expects the mobile
# verifier to reject the result with the given message.
expect_ish_mobile_rejection() {
    local repo="${1}" label="${2}" expected="${3}" mutation="${4}"
    local dir="${repo}/case-${label}" status=0 output=""

    cp -R "${repo}/good" "${dir}"
    (cd -- "${dir}" && eval "${mutation}")
    output="$(release_ish_verify_bundle "${dir}" "${version}" ios-mobile 2>&1)" || status="$?"
    (( status != 0 )) || fail "${label}: the mobile verifier accepted the bundle"
    [[ "${output}" == *"${expected}"* ]] || \
        fail "${label}: expected '${expected}' in: ${output}"
}

test_ish_mobile_bundle_is_reproducible_and_verified() (
    set -euo pipefail
    local repo version second entries manifest
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.40.0"

    make_ish_mobile_fixture "${repo}" "${version}"
    release_ish_verify_archive "${repo}/mobile.tar.gz" "${version}" ios-mobile
    release_main verify-ish-mobile-archive "${repo}/mobile.tar.gz" "${version}"

    entries="$(tar -tzf "${repo}/mobile.tar.gz" | LC_ALL=C sort)"
    assert_eq "SHA256SUMS
ish-compatibility-v1.json
leg
leg-bridge
leg-tui
leg-ui-supervisor
leg-web" "${entries}" \
        "the mobile archive carries the five mobile binaries, the manifest, and SHA256SUMS"

    second="${repo}/second.tar.gz"
    release_main ish-mobile-bundle "${version}" "${repo}/binaries" "${second}"
    assert_eq "$(release_sha256_sum -- "${repo}/mobile.tar.gz" | cut -d' ' -f1)" \
        "$(release_sha256_sum -- "${second}" | cut -d' ' -f1)" \
        "the mobile archive is byte-for-byte reproducible"

    manifest="${repo}/good/ish-compatibility-v1.json"
    assert_eq "ios-mobile ${version} i686-unknown-linux-musl" \
        "$(node -e 'const m = require(process.argv[1]); console.log(m.bundle_kind, m.leg_version, m.target)' "${manifest}")" \
        "the mobile manifest records its kind, the release version, and the target"
    assert_eq "leg leg-tui leg-web leg-ui-supervisor leg-bridge" \
        "$(node -e 'console.log(require(process.argv[1]).binaries.map((b) => b.name).join(" "))' "${manifest}")" \
        "the mobile manifest lists the five mobile binaries"
    assert_eq "leg --version leg-tui --version leg-web --version leg-ui-supervisor --version leg-bridge --version" \
        "$(node -e 'console.log(require(process.argv[1]).binaries.map((b) => b.version_command).join(" "))' "${manifest}")" \
        "the mobile manifest records the exact version command for every binary"
)

test_ish_mobile_bundle_rejects_wrong_inputs() (
    set -euo pipefail
    local repo version status output generic name
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.40.0"

    make_ish_mobile_fixture "${repo}" "${version}"

    for name in leg-bridge leg-web; do
        mkdir "${repo}/no-${name}"
        cp "${repo}/binaries/"* "${repo}/no-${name}/"
        rm "${repo}/no-${name}/${name}"
        status=0
        output="$(release_ish_bundle "${version}" "${repo}/no-${name}" "${repo}/no-${name}.tar.gz" ios-mobile 2>&1)" \
            || status="$?"
        assert_rc_nonzero "${status}"
        [[ "${output}" == *"iSH binary '${name}' missing"* ]] || \
            fail "the mobile bundle must name the missing ${name}: ${output}"
        [[ ! -e "${repo}/no-${name}.tar.gz" ]] || fail "a rejected mobile bundle leaves no archive behind"
    done

    status=0
    output="$(release_ish_bundle "${version}" "${repo}/binaries" "${repo}/unknown.tar.gz" ios 2>&1)" \
        || status="$?"
    assert_rc_nonzero "${status}"
    [[ "${output}" == *"unknown iSH bundle kind 'ios'"* ]] || \
        fail "an unknown bundle kind must be rejected: ${output}"

    expect_ish_mobile_rejection "${repo}" missing-binary "must contain exactly" \
        'rm leg-bridge'
    expect_ish_mobile_rejection "${repo}" missing-manifest "must contain exactly" \
        'rm ish-compatibility-v1.json'
    expect_ish_mobile_rejection "${repo}" extra-file "must contain exactly" \
        'cp leg leg-extra'
    expect_ish_mobile_rejection "${repo}" wrong-target "target 'x86_64-unknown-linux-musl'" \
        'edit_ish_manifest . "manifest.target = \"x86_64-unknown-linux-musl\"" && release_ish_write_checksums . ios-mobile'
    expect_ish_mobile_rejection "${repo}" stale-version "leg_version '0.39.0'" \
        'edit_ish_manifest . "manifest.leg_version = \"0.39.0\"" && release_ish_write_checksums . ios-mobile'
    expect_ish_mobile_rejection "${repo}" missing-kind "bundle_kind 'undefined'" \
        'edit_ish_manifest . "delete manifest.bundle_kind" && release_ish_write_checksums . ios-mobile'
    expect_ish_mobile_rejection "${repo}" wrong-kind "bundle_kind 'generic'" \
        'edit_ish_manifest . "manifest.bundle_kind = \"generic\"" && release_ish_write_checksums . ios-mobile'
    expect_ish_mobile_rejection "${repo}" wrong-version-command "must record 'leg-bridge --version'" \
        'edit_ish_manifest . "manifest.binaries[4].version_command = \"leg-bridge --help\"" && release_ish_write_checksums . ios-mobile'
    expect_ish_mobile_rejection "${repo}" wrong-binary-digest "binary 'leg-bridge' digest does not match" \
        'edit_ish_manifest . "manifest.binaries[4].sha256 = \"0\".repeat(64)" && release_ish_write_checksums . ios-mobile'
    expect_ish_mobile_rejection "${repo}" changed-binary "checksums do not verify" \
        'printf x >>leg-bridge'
    expect_ish_mobile_rejection "${repo}" not-elf32 "is not an ELF32 executable" \
        'make_elf_fixture leg-bridge 2 62 && release_ish_write_checksums . ios-mobile'
    expect_ish_mobile_rejection "${repo}" malformed-sums "must cover every bundle file" \
        'printf "not a checksum line\n" >>SHA256SUMS'
    expect_ish_mobile_rejection "${repo}" incomplete-sums "must cover every bundle file" \
        'grep -v "[ *]leg-bridge$" SHA256SUMS >sums.tmp; mv sums.tmp SHA256SUMS'
    expect_ish_mobile_rejection "${repo}" duplicate-sums "must cover every bundle file" \
        'grep "[ *]leg$" SHA256SUMS >sums.tmp; cat sums.tmp >>SHA256SUMS; rm sums.tmp'
    expect_ish_mobile_rejection "${repo}" unknown-sums "checksums do not verify" \
        'printf "%064d  leg-extra\n" 0 >>SHA256SUMS'
    # This unknown name resolves to a bundle file, so its digest verifies and
    # only the coverage check can catch it.
    expect_ish_mobile_rejection "${repo}" aliased-sums "must cover every bundle file" \
        'release_sha256_sum -- leg | sed "s|[ *]leg$| ./leg|" >>SHA256SUMS'

    # The generic bundle cannot stand in for the mobile one, nor the other way
    # round.
    generic="${repo}/generic.tar.gz"
    release_ish_bundle "${version}" "${repo}/binaries" "${generic}"
    status=0
    output="$(release_main verify-ish-mobile-archive "${generic}" "${version}" 2>&1)" || status="$?"
    assert_rc_nonzero "${status}"
    [[ "${output}" == *"must contain exactly"* ]] || \
        fail "the mobile verifier must reject the generic archive: ${output}"
    status=0
    release_ish_verify_archive "${repo}/mobile.tar.gz" "${version}" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    # Nor can a self-consistent generic bundle that claims the mobile kind.
    cp -R "${repo}/good" "${repo}/kind-in-generic"
    rm "${repo}/kind-in-generic/leg-bridge"
    release_ish_write_manifest "${version}" "${repo}/kind-in-generic" generic
    edit_ish_manifest "${repo}/kind-in-generic" 'manifest.bundle_kind = "ios-mobile"'
    release_ish_write_checksums "${repo}/kind-in-generic"
    status=0
    output="$(release_ish_verify_bundle "${repo}/kind-in-generic" "${version}" 2>&1)" || status="$?"
    assert_rc_nonzero "${status}"
    [[ "${output}" == *"must not declare bundle_kind"* ]] || \
        fail "the generic verifier must reject a bundle_kind: ${output}"
)

test_ish_elf_validation() (
    set -euo pipefail
    local repo status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT

    make_elf_fixture "${repo}/i386" 1 3
    release_ish_validate_elf_i386 "${repo}/i386"

    make_elf_fixture "${repo}/x86-64" 2 62
    status=0
    release_ish_validate_elf_i386 "${repo}/x86-64" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    printf 'not an elf file\n' >"${repo}/text"
    status=0
    release_ish_validate_elf_i386 "${repo}/text" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    status=0
    release_ish_validate_elf_i386 "${repo}/missing" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

test_ish_version_output_check() (
    set -euo pipefail
    local status name

    # `leg` is versioned with the release, so it must report that version.
    status=0
    release_ish_verify_version_output leg 0.41.0 "leg 0.41.0" >/dev/null || status="$?"
    (( status == 0 )) || fail "leg must report the release version"

    status=0
    release_ish_verify_version_output leg 0.41.0 "leg 0.1.0" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    status=0
    release_ish_verify_version_output leg 0.41.0 "leg 0.41.0 (dirty)" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    # `leg-bridge` is built from the release crate as well.
    status=0
    release_ish_verify_version_output leg-bridge 0.41.0 "leg-bridge 0.41.0" >/dev/null || status="$?"
    (( status == 0 )) || fail "leg-bridge must report the release version"

    status=0
    release_ish_verify_version_output leg-bridge 0.41.0 "leg-bridge 0.40.0" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    # The companions keep their own crate versions, so the bundle only requires
    # a semver from them, the same contract the desktop release rows enforce.
    for name in leg-tui leg-web leg-ui-supervisor; do
        status=0
        release_ish_verify_version_output "${name}" 0.41.0 "${name} 0.1.0" >/dev/null || status="$?"
        (( status == 0 )) || fail "${name} must report its own crate version"

        status=0
        release_ish_verify_version_output "${name}" 0.41.0 "${name}" >/dev/null 2>&1 || status="$?"
        assert_rc_nonzero "${status}"

        status=0
        release_ish_verify_version_output "${name}" 0.41.0 "${name} 0.1.0 (stale)" >/dev/null 2>&1 || status="$?"
        assert_rc_nonzero "${status}"
    done

    # The smoke parses the whole container transcript, so the check has to
    # survive the echoed command lines around each version.
    output="+ leg --version
leg 0.41.0
+ leg-tui --version
leg-tui 0.1.0
+ leg-web --version
leg-web 0.1.0
+ leg-ui-supervisor --version
leg-ui-supervisor 0.1.0"
    for name in leg leg-tui leg-web leg-ui-supervisor; do
        status=0
        release_ish_verify_version_output "${name}" 0.41.0 "${output}" >/dev/null || status="$?"
        (( status == 0 )) || fail "${name} must be recognised in the smoke transcript"
    done

    # Only the usage line proves that the bridge started; the echoed command
    # line alone does not.
    status=0
    release_ish_verify_bridge_help "+ leg-bridge --help
usage: leg-bridge [--version|-V] [--help|-h]

Reads one capability-bridge request" >/dev/null || status="$?"
    (( status == 0 )) || fail "the bridge usage must be recognised in the smoke transcript"

    status=0
    release_ish_verify_bridge_help "+ leg-bridge --help
sh: leg-bridge: not found" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

test_manifest_and_lockfile_version_reads() (
    set -euo pipefail
    local repo
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}" "0.3.7"

    assert_eq "0.3.7" "$(release_manifest_version "${repo}/Cargo.toml")" "manifest version read"
    assert_eq "0.3.7" "$(release_lockfile_version "${repo}/Cargo.lock")" "lockfile version read"
)

test_verify_tag_matches_manifest() (
    set -euo pipefail
    local repo status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}" "0.2.0"

    release_verify_tag_matches_manifest "v0.2.0" "${repo}/Cargo.toml" "${repo}/Cargo.lock"

    status=0
    release_verify_tag_matches_manifest "v0.2.1" "${repo}/Cargo.toml" "${repo}/Cargo.lock" \
        >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    status=0
    release_verify_tag_matches_manifest "not-a-tag" "${repo}/Cargo.toml" "${repo}/Cargo.lock" \
        >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

test_release_bump_rules() (
    set -euo pipefail
    assert_eq "minor" "$(release_bump_kind_for_subject 'feat(core): add a feature')" \
        "feature subjects bump minor"
    assert_eq "patch" "$(release_bump_kind_for_subject 'fix: correct a bug')" \
        "fix subjects bump patch"
    assert_eq "patch" "$(release_bump_kind_for_subject 'maintenance update')" \
        "other subjects bump patch"
    assert_eq "0.2.0" "$(release_next_version v0.1.7 minor)" \
        "minor bump resets patch"
    assert_eq "v0.1.1" "$(release_next_tag v0.1.0 patch)" \
        "patch bump increments patch"
)

test_first_release_uses_current_manifest_version() (
    set -euo pipefail
    local repo before_head tag
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_git_fixture "${repo}" "fix: prepare first release"
    before_head="$(git -C "${repo}" rev-parse HEAD)"

    tag="$(cd "${repo}" && release_create_tag)"

    assert_eq "v0.1.0" "${tag}" "first release uses the current version"
    assert_eq "0.1.0" "$(cd "${repo}" && release_manifest_version)" \
        "first release leaves the manifest version unchanged"
    assert_eq "0.1.0" "$(cd "${repo}" && release_lockfile_version)" \
        "first release leaves the lockfile version unchanged"
    assert_eq "${before_head}" "$(git -C "${repo}" rev-parse "${tag}^{commit}")" \
        "first release tags the existing commit"
)

test_first_release_commits_generated_changelog_after_tag() (
    set -euo pipefail
    local repo tag notes
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_git_fixture "${repo}" "fix: prepare first release"

    tag="$(cd "${repo}" && release_create_tag)"
    (
        cd "${repo}"
        release_generate_changelog CHANGELOG.md
        release_generate_release_notes "${tag}" >release-notes.md
        git add CHANGELOG.md
        git commit -q -m "docs: regenerate changelog [skip ci]"
    )
    notes="$(<"${repo}/release-notes.md")"

    assert_eq "v0.1.0" "${tag}" "first release tag"
    assert_eq "docs: regenerate changelog [skip ci]" \
        "$(git -C "${repo}" log -1 --format=%s)" \
        "changelog is committed separately after tagging"
    assert_eq "$(git -C "${repo}" rev-parse "${tag}^{commit}")" \
        "$(git -C "${repo}" rev-parse HEAD^)" \
        "release tag remains on the pre-changelog commit"
    grep -F "## ${tag}" "${repo}/CHANGELOG.md" >/dev/null
    grep -F "fix: prepare first release" "${repo}/CHANGELOG.md" >/dev/null
    grep -F "fix: prepare first release" <<<"${notes}" >/dev/null
)

test_feature_release_updates_manifest_and_lockfile() (
    set -euo pipefail
    local repo tag version
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_git_fixture "${repo}"
    git -C "${repo}" tag v0.1.0
    printf 'feature\n' >"${repo}/feature.txt"
    git -C "${repo}" add feature.txt
    git -C "${repo}" commit -q -m "feat: add release behavior"

    tag="$(cd "${repo}" && release_create_tag)"
    version="${tag#v}"

    assert_eq "v0.2.0" "${tag}" "feature commit creates a minor release"
    assert_eq "${version}" "$(cd "${repo}" && release_manifest_version)" \
        "manifest matches the feature tag"
    assert_eq "${version}" "$(cd "${repo}" && release_lockfile_version)" \
        "lockfile matches the feature tag"
    assert_eq "$(git -C "${repo}" rev-parse HEAD)" \
        "$(git -C "${repo}" rev-parse "${tag}^{commit}")" \
        "feature tag points at the version update commit"
    assert_eq "chore(release): ${tag} [skip ci]" \
        "$(git -C "${repo}" log -1 --format=%s "${tag}")" \
        "version update commit is excluded from the next release"
)

test_patch_release_updates_manifest_and_lockfile() (
    set -euo pipefail
    local repo tag version
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_git_fixture "${repo}"
    git -C "${repo}" tag v0.1.0
    printf 'fix\n' >"${repo}/fix.txt"
    git -C "${repo}" add fix.txt
    git -C "${repo}" commit -q -m "fix: repair release behavior"

    tag="$(cd "${repo}" && release_create_tag)"
    version="${tag#v}"

    assert_eq "v0.1.1" "${tag}" "fix commit creates a patch release"
    assert_eq "${version}" "$(cd "${repo}" && release_manifest_version)" \
        "patch manifest matches tag"
    assert_eq "${version}" "$(cd "${repo}" && release_lockfile_version)" \
        "patch lockfile matches tag"
)

test_release_workflow_pushes_the_branch_and_the_tag_atomically() (
    set -euo pipefail
    local push_line
    push_line="$(grep -F 'git push' "${ROOT}/.github/workflows/release.yml")"

    case "${push_line}" in
        *"--atomic"*) ;;
        *) fail "the release push is atomic" ;;
    esac
    case "${push_line}" in
        *'HEAD:'*'refs/tags/'*) ;;
        *) fail "the release push carries the branch and the tag" ;;
    esac
)

test_release_workflow_uses_registry_and_release_guards() (
    set -euo pipefail
    local workflow="${ROOT}/.github/workflows/release.yml" publish_timeout

    publish_timeout="$(awk '/^  publish:$/ { in_publish = 1; next } in_publish && /^    timeout-minutes:/ { print; exit }' "${workflow}")"
    assert_eq '    timeout-minutes: 45' "${publish_timeout}" \
        "the publish job allows the registry readiness window"
    grep -F 'prepare-github-release' "${workflow}" >/dev/null || \
        fail "the workflow checks for an existing published release"
    grep -F 'publish-npm-packages' "${workflow}" >/dev/null || \
        fail "the workflow calls the shared npm publish helper"
    grep -F 'release_state' "${workflow}" >/dev/null || \
        fail "the workflow handles the release guard result"
    grep -F "dist_tag='beta'" "${workflow}" >/dev/null || \
        fail "the workflow selects the beta dist-tag when channels are enabled"
    grep -F 'release_create_args+=(--prerelease)' "${workflow}" >/dev/null || \
        fail "the workflow marks beta GitHub Releases as prereleases"
)

test_release_readme_documents_registry_recovery() (
    set -euo pipefail

    grep -F 'waits up to 30' "${ROOT}/README.md" >/dev/null || \
        fail "README documents the registry wait limit"
    grep -F 'leaves the root' "${ROOT}/README.md" >/dev/null || \
        fail "README documents that timeout leaves the root unpublished"
    grep -F 'skips versions npm already serves' "${ROOT}/README.md" >/dev/null || \
        fail "README documents rerun skipping"
    grep -F 'Allow npm' "${ROOT}/README.md" >/dev/null || \
        fail "README documents the npm dist-tag setting"
    grep -F 'RELEASE_CHANNELS=true' "${ROOT}/README.md" >/dev/null || \
        fail "README documents the release channel switch"
    grep -F 'npm i -g @shukelabs/leg@beta' "${ROOT}/README.md" >/dev/null || \
        fail "README documents beta installation"
    grep -F '14:00Z' "${ROOT}/README.md" >/dev/null || \
        fail "README documents the promotion schedule"
)

test_release_workflow_separates_promotion_triggers() (
    set -euo pipefail
    local workflow="${ROOT}/.github/workflows/release.yml" promotion

    grep -F "cron: '0 14 * * *'" "${workflow}" >/dev/null || \
        fail "release workflow has the daily promotion schedule"
    grep -F 'workflow_dispatch:' "${workflow}" >/dev/null || \
        fail "release workflow supports manual promotion"
    grep -F 'if: ${{ github.event_name == '\''push'\'' }}' "${workflow}" >/dev/null || \
        fail "tag job runs only for merges"
    grep -F "group: release-\${{ github.event_name == 'push' && github.ref_name || 'promotion' }}" "${workflow}" >/dev/null || \
        fail "promotion runs have a separate concurrency group"
    grep -F 'PROMOTE_VERSION: ${{ inputs.version }}' "${workflow}" >/dev/null || \
        fail "dispatch input is passed through the promotion environment"
    promotion="$(sed -n '/^  promote:/,$p' "${workflow}")"
    [[ "${promotion}" != *'npm publish'* ]] || fail "promotion job does not run npm publish"
    [[ "${promotion}" != *'create-tag'* ]] || fail "promotion job does not create a tag"
    [[ "${promotion}" != *'cargo build'* ]] || fail "promotion job does not build binaries"
)

test_release_github_release_guard_reuses_published_and_cleans_drafts() (
    set -euo pipefail
    local repo status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fake_github_cli "${repo}"
    : >"${repo}/gh.log"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_GH_LOG="${repo}/gh.log"

    export FAKE_GH_MODE=published
    status=0
    release_github_prepare_release owner/repo v0.1.0 || status="$?"
    assert_eq 0 "${status}" "published release is reused"
    ! grep -F -- '--method DELETE' "${repo}/gh.log" || \
        fail "published release lookup never deletes a release"

    : >"${repo}/gh.log"
    export FAKE_GH_MODE=draft
    status=0
    release_github_prepare_release owner/repo v0.1.0 || status="$?"
    assert_eq 10 "${status}" "an incomplete draft requests a fresh release"
    grep -F -- '--method DELETE repos/owner/repo/releases/42' "${repo}/gh.log" >/dev/null || \
        fail "the matching incomplete draft is deleted"

    : >"${repo}/gh.log"
    export FAKE_GH_MODE=error
    status=0
    release_github_prepare_release owner/repo v0.1.0 || status="$?"
    assert_eq 2 "${status}" "a non-404 release lookup error blocks creation"
)

test_atomic_push_leaves_neither_the_commit_nor_the_tag() (
    set -euo pipefail
    local remote control work clone status moved_commit release_commit
    remote="$(mktemp -d)"
    control="$(mktemp -d)"
    work="$(mktemp -d)"
    clone="$(mktemp -d)"
    trap 'rm -rf "${remote}" "${control}" "${work}" "${clone}"' EXIT

    make_release_remote "${remote}"
    make_release_remote "${control}"
    git init -q "${work}"
    git -C "${work}" symbolic-ref HEAD refs/heads/main
    git -C "${work}" config user.email "release-test@leg.local"
    git -C "${work}" config user.name "leg release test"
    git -C "${work}" remote add origin "${remote}"
    git -C "${work}" remote add control "${control}"
    printf 'seed\n' >"${work}/seed.txt"
    git -C "${work}" add seed.txt
    git -C "${work}" commit -q -m "chore: seed the release remote"
    git -C "${work}" push -q origin main
    git -C "${work}" push -q control main

    # main moves forward on both remotes after this checkout was made.
    git clone -q "${remote}" "${clone}"
    git -C "${clone}" config user.email "release-test@leg.local"
    git -C "${clone}" config user.name "leg release test"
    git -C "${clone}" remote add control "${control}"
    printf 'moved\n' >"${clone}/moved.txt"
    git -C "${clone}" add moved.txt
    git -C "${clone}" commit -q -m "chore: move main forward"
    git -C "${clone}" push -q origin main
    git -C "${clone}" push -q control main
    moved_commit="$(git -C "${clone}" rev-parse HEAD)"

    printf 'release\n' >"${work}/release.txt"
    git -C "${work}" add release.txt
    git -C "${work}" commit -q -m "chore(release): v0.1.0 [skip ci]"
    git -C "${work}" tag v0.1.0
    release_commit="$(git -C "${work}" rev-parse HEAD)"

    # The plain push is what left the orphan tag behind: the branch is
    # rejected, the tag is still created.
    status=0
    git -C "${work}" push control HEAD:main refs/tags/v0.1.0 >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "v0.1.0" "$(git -C "${control}" tag --list 'v0.1.0')" \
        "a plain push leaves the tag behind when the branch is rejected"

    status=0
    git -C "${work}" push --atomic origin HEAD:main refs/tags/v0.1.0 >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "" "$(git -C "${remote}" tag --list 'v0.1.0')" \
        "an atomic push leaves no tag behind"
    assert_eq "${moved_commit}" "$(git -C "${remote}" rev-parse main)" \
        "an atomic push leaves the remote branch where it was"
    assert_eq "" \
        "$(git -C "${remote}" for-each-ref --format='%(refname)' --points-at "${release_commit}")" \
        "an atomic push leaves the remote without a reference to the release commit"
)

test_release_skips_a_tag_that_exists_outside_head_history() (
    set -euo pipefail
    local repo tag version orphan_commit
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_git_fixture "${repo}" "fix: prepare a release"
    git -C "${repo}" tag v0.1.0
    printf 'fix\n' >"${repo}/fix.txt"
    git -C "${repo}" add fix.txt
    git -C "${repo}" commit -q -m "fix: repair the release flow"

    # A tag left behind by a rejected push points at a commit that is not in
    # HEAD's history.
    git -C "${repo}" commit -q --allow-empty -m "chore(release): v0.1.1 [skip ci]"
    orphan_commit="$(git -C "${repo}" rev-parse HEAD)"
    git -C "${repo}" tag v0.1.1
    git -C "${repo}" reset -q --hard HEAD^

    tag="$(cd "${repo}" && release_create_tag 2>"${repo}/stderr.txt")"
    version="${tag#v}"

    assert_eq "v0.1.2" "${tag}" "the tag that exists away from HEAD is skipped"
    grep -F "v0.1.1" "${repo}/stderr.txt" >/dev/null \
        || fail "the skipped tag is named on stderr"
    assert_eq "${version}" "$(cd "${repo}" && release_manifest_version)" \
        "the manifest matches the chosen tag"
    assert_eq "${version}" "$(cd "${repo}" && release_lockfile_version)" \
        "the lockfile matches the chosen tag"
    assert_eq "$(git -C "${repo}" rev-parse HEAD)" \
        "$(git -C "${repo}" rev-parse "${tag}^{commit}")" \
        "the chosen tag points at the release commit"
    assert_eq "${orphan_commit}" "$(git -C "${repo}" rev-parse "refs/tags/v0.1.1^{commit}")" \
        "the skipped tag is left where it was"
)

test_release_notes_cover_every_commit_since_the_last_merged_tag() (
    set -euo pipefail
    local repo tag notes changelog
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_git_fixture "${repo}" "chore: release baseline"
    git -C "${repo}" tag v0.1.0
    printf 'docs\n' >"${repo}/docs.txt"
    git -C "${repo}" add docs.txt
    git -C "${repo}" commit -q -m "docs: describe the first change"
    printf 'feat\n' >"${repo}/feat.txt"
    git -C "${repo}" add feat.txt
    git -C "${repo}" commit -q -m "feat: add the first feature"

    # A change that never reached main, tagged by a release run whose branch
    # push was rejected. The feature commit asks for v0.2.0, so the orphan
    # tag takes that name.
    git -C "${repo}" commit -q --allow-empty -m "fix: a change that never reached main"
    git -C "${repo}" tag v0.2.0
    git -C "${repo}" reset -q --hard HEAD^

    tag="$(cd "${repo}" && release_create_tag 2>/dev/null)"
    notes="$(cd "${repo}" && release_generate_release_notes "${tag}")"
    changelog="$(cd "${repo}" && release_generate_changelog -)"

    assert_eq "v0.2.1" "${tag}" "the tag that exists away from HEAD is skipped"
    assert_eq "## v0.2.1 ($(git -C "${repo}" log -1 --format=%cs "${tag}^{commit}"))" \
        "$(printf '%s\n' "${notes}" | grep '^## ')" \
        "the release notes name the new tag"
    assert_eq "- feat: add the first feature
- docs: describe the first change" \
        "$(printf '%s\n' "${notes}" | grep '^- ')" \
        "the release notes cover every commit since the last tag"
    assert_eq "" "$(printf '%s\n' "${notes}" | grep -F 'a change that never reached main' || true)" \
        "the release notes leave the orphaned change out"
    assert_eq "" "$(printf '%s\n' "${changelog}" | grep -F 'a change that never reached main' || true)" \
        "the changelog leaves the orphaned change out"
    grep -F "feat: add the first feature" <<<"${changelog}" >/dev/null \
        || fail "the changelog covers the commits since the last tag"
)

test_changelog_groups_tags_and_filters_skip_ci_commits() (
    set -euo pipefail
    local repo generated group
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"

    generated="$(cd "${repo}" && release_generate_changelog -)"
    assert_eq "_Generated from release tags with \`bash scripts/release.sh generate-changelog\`._" \
        "$(printf '%s\n' "${generated}" | grep -F 'Generated from release tags')" \
        "generated-from-tags header"
    assert_eq "## v0.2.2 (2026-03-05)
## v0.2.1 … v0.2.0 (2026-02-01)
## v0.1.0 (2026-01-01)" \
        "$(printf '%s\n' "${generated}" | grep '^## ')" \
        "same-day release tags are grouped"

    group="$(printf '%s\n' "${generated}" | sed -n '/^## v0.2.1 /,/^## v0.1.0 /p')"
    assert_eq "### Features
### Fixes
### Refactors
### Performance
### Docs
### Other Changes" \
        "$(printf '%s\n' "${group}" | grep '^### ')" \
        "changelog buckets use a fixed order"
    assert_eq "- feat: add the first feature
- feat: add the second feature" \
        "$(printf '%s\n' "${group}" | sed -n '/^### Features$/,/^$/p' | grep '^- ')" \
        "feature commits are listed in commit order"
    assert_eq "- unconventional subject line" \
        "$(printf '%s\n' "${group}" | sed -n '/^### Other Changes$/,/^$/p' | grep '^- ')" \
        "unconventional subjects are retained"
    assert_eq "" "$(printf '%s\n' "${generated}" | grep -F '[skip ci]' || true)" \
        "release and changelog commits are omitted"
)

test_release_notes_cover_only_requested_tag() (
    set -euo pipefail
    local repo generated
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"

    generated="$(cd "${repo}" && release_generate_release_notes v0.2.1)"

    assert_eq "## v0.2.1 (2026-02-01)" \
        "$(printf '%s\n' "${generated}" | grep '^## ')" \
        "release notes name the requested tag"
    assert_eq "- fix: correct the first feature
- refactor: tidy the first feature
- perf: speed up the first feature
- unconventional subject line" \
        "$(printf '%s\n' "${generated}" | grep '^- ')" \
        "release notes include only commits between tags"
    assert_eq "" "$(printf '%s\n' "${generated}" | grep -F 'fix: adjust after the release' || true)" \
        "later commits are excluded"
    assert_eq "" "$(printf '%s\n' "${generated}" | grep -F '[skip ci]' || true)" \
        "release commits are excluded"
)

test_changelog_writes_idempotently_and_preserves_existing_file_on_error() (
    set -euo pipefail
    local repo generated status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"

    generated="$(cd "${repo}" && release_generate_changelog -)"
    (cd "${repo}" && release_generate_changelog CHANGELOG.md)
    assert_eq "${generated}" "$(cat "${repo}/CHANGELOG.md")" \
        "file output matches generated output"
    (cd "${repo}" && release_generate_changelog CHANGELOG.md)
    assert_eq "${generated}" "$(cat "${repo}/CHANGELOG.md")" \
        "a second run leaves the changelog unchanged"

    printf 'sentinel\n' >"${repo}/CHANGELOG.md"
    status=0
    (
        cd "${repo}"
        # shellcheck disable=SC2329  # invoked indirectly by the changelog writer
        release_tags_desc() { return 1; }
        release_generate_changelog CHANGELOG.md
    ) >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "sentinel" "$(cat "${repo}/CHANGELOG.md")" \
        "a failed tag lookup does not replace the changelog"
    assert_eq "" "$(cd "${repo}" && find . -maxdepth 1 -name 'CHANGELOG.md.*' -print)" \
        "a failed generation leaves no temporary file"
)

test_changelog_without_release_tags() (
    set -euo pipefail
    local repo generated
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_git_fixture "${repo}" "feat: untagged work"

    generated="$(cd "${repo}" && release_generate_changelog -)"

    assert_eq "No release tags yet." \
        "$(printf '%s\n' "${generated}" | grep -F 'No release tags')" \
        "an untagged repository renders the empty-changelog notice"
)

test_npm_platform_matrix_and_staging() (
    set -euo pipefail
    local repo version expected output status host_platform command repository_url
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    repository_url='git+https://github.com/SHUKE-LABS/leg.git'

    expected="leg
leg-linux-x64
leg-linux-arm64
leg-linux-arm
leg-darwin-x64
leg-darwin-arm64
leg-win32-x64"
    assert_eq "${expected}" "$(release_npm_package_directories)" \
        "npm package directory matrix"

    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"
    release_npm_validate_package_set "${version}" "${repo}/npm-packages"

    assert_eq '@shukelabs/leg' \
        "$(node -e 'console.log(require(process.argv[1]).name)' "${repo}/npm-packages/leg/package.json")" \
        "root npm package name"
    assert_eq 'leg,leg-tui,leg-web' \
        "$(node -e 'console.log(Object.keys(require(process.argv[1]).bin).sort().join(","))' "${repo}/npm-packages/leg/package.json")" \
        "root exposes the three user commands only"
    assert_eq "${repository_url}" \
        "$(node -e 'console.log(require(process.argv[1]).repository.url)' "${repo}/npm-packages/leg/package.json")" \
        "root npm package repository URL"
    local package_key target _npm_os _npm_cpu archive binary suffix name
    while IFS='|' read -r package_key target _npm_os _npm_cpu archive binary; do
        assert_eq "${repository_url}" \
            "$(node -e 'console.log(require(process.argv[1]).repository.url)' "${repo}/npm-packages/leg-${package_key}/package.json")" \
            "${package_key} npm package repository URL"
        suffix="${binary#leg}"
        for name in leg leg-tui leg-web leg-ui-supervisor; do
            [[ -f "${repo}/npm-packages/leg-${package_key}/bin/${name}${suffix}" ]] || fail "${package_key} missing ${name}"
            if [[ -z "${suffix}" ]]; then
                [[ -x "${repo}/npm-packages/leg-${package_key}/bin/${name}" ]] || fail "${name} must be executable"
            fi
        done
    done < <(release_npm_platform_rows)
    assert_eq "${version}" \
        "$(node -e 'console.log(require(process.argv[1]).version)' "${repo}/npm-packages/leg-linux-arm/package.json")" \
        "linux-arm (armv7 musl) platform npm package version"
    assert_eq 'arm' \
        "$(node -e 'console.log(require(process.argv[1]).cpu[0])' "${repo}/npm-packages/leg-linux-arm/package.json")" \
        "linux-arm platform npm package cpu"

    link_npm_shim_node_modules "${repo}"
    host_platform="$(node -p 'process.platform')"
    for command in leg leg-tui leg-web; do
        # Windows fixtures are text, so exercise the real resolver on every
        # platform and execute the shell fixtures only on Unix hosts.
        node - "${repo}/npm-packages/leg/bin/${command}.js" "${command}" <<'NODE'
const assert = require('assert/strict');
const path = require('path');
const { resolvePlatformBinary } = require(process.argv[2]);
for (const [platform, arch] of [
  ['linux', 'x64'], ['linux', 'arm64'], ['linux', 'arm'],
  ['darwin', 'x64'], ['darwin', 'arm64'], ['win32', 'x64'],
]) {
  const result = resolvePlatformBinary(platform, arch);
  assert.equal(result.packageName, `@shukelabs/leg-${platform}-${arch}`);
  assert.equal(path.basename(result.binaryPath), process.argv[3] + (platform === 'win32' ? '.exe' : ''));
}
for (const [platform, arch] of [['freebsd', 'x64'], ['linux', 'ppc64']]) {
  assert.throws(() => resolvePlatformBinary(platform, arch), {
    message: `platform not supported (${platform}/${arch})`,
  });
}
NODE
        if [[ "${host_platform}" != 'win32' ]]; then
            output="$(node "${repo}/npm-packages/leg/bin/${command}.js" --version)"
            assert_eq "${command} ${version}" "${output}" "${command} npm shim forwards to native binary"
            status=0
            node "${repo}/npm-packages/leg/bin/${command}.js" --invalid >/dev/null 2>&1 || status="$?"
            assert_eq 9 "${status}" "${command} shim forwards argv and native exit status"
        fi
    done

    # The shim fixture's node_modules would otherwise fail the root package's
    # file count and mask which check rejects the cases below.
    rm -rf "${repo}/npm-packages/leg/node_modules"
    release_npm_validate_package_set "${version}" "${repo}/npm-packages"
    for command in leg-tui leg-web; do
        mv "${repo}/npm-packages/leg/bin/${command}.js" "${repo}/shim-backup"
        status=0
        release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
        assert_rc_nonzero "${status}"
        mv "${repo}/shim-backup" "${repo}/npm-packages/leg/bin/${command}.js"
    done
    for name in leg leg-tui leg-web leg-ui-supervisor; do
        mv "${repo}/npm-packages/leg-win32-x64/bin/${name}.exe" "${repo}/binary-backup"
        status=0
        release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
        assert_rc_nonzero "${status}"
        mv "${repo}/binary-backup" "${repo}/npm-packages/leg-win32-x64/bin/${name}.exe"
    done
    cp "${repo}/npm-packages/leg/package.json" "${repo}/manifest-backup"
    node - "${repo}/npm-packages/leg/package.json" <<'NODE'
const fs = require('fs');
const file = process.argv[2];
const manifest = JSON.parse(fs.readFileSync(file));
manifest.repository.url = 'git+https://github.com/example/other.git';
fs.writeFileSync(file, JSON.stringify(manifest));
NODE
    status=0
    release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    cp "${repo}/manifest-backup" "${repo}/npm-packages/leg/package.json"
    for command in leg-tui leg-web leg-ui-supervisor; do
        node - "${repo}/npm-packages/leg/package.json" "${command}" <<'NODE'
const fs = require('fs');
const file = process.argv[2];
const manifest = JSON.parse(fs.readFileSync(file));
if (process.argv[3] === 'leg-ui-supervisor') manifest.bin['leg-ui-supervisor'] = 'bin/leg-ui-supervisor.js';
else manifest.bin[process.argv[3]] = 'bin/leg.js';
fs.writeFileSync(file, JSON.stringify(manifest));
NODE
        status=0
        release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
        assert_rc_nonzero "${status}"
        cp "${repo}/manifest-backup" "${repo}/npm-packages/leg/package.json"
    done
    printf 'extra\n' >"${repo}/npm-packages/leg-linux-arm/bin/extra"
    status=0
    release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    rm "${repo}/npm-packages/leg-linux-arm/bin/extra"
    mv "${repo}/npm-packages/leg-darwin-arm64/THIRD_PARTY_NOTICES.txt" "${repo}/notice-backup"
    status=0
    release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    mv "${repo}/notice-backup" "${repo}/npm-packages/leg-darwin-arm64/THIRD_PARTY_NOTICES.txt"

    printf '%s\n' '{"name":"@shukelabs/leg-linux-x64","version":"0.0.1"}' \
        >"${repo}/npm-packages/leg-linux-x64/package.json"
    status=0
    release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

test_npm_staging_rejects_incomplete_archives() (
    set -euo pipefail
    local repo version name output status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_npm_archive_fixture "${repo}" "${version}"
    mkdir "${repo}/unpacked"
    tar -xzf "${repo}/dist/leg-${version}-x86_64-unknown-linux-musl.tar.gz" -C "${repo}/unpacked"
    for name in leg-tui leg-web leg-ui-supervisor; do
        mv "${repo}/unpacked/${name}" "${repo}/binary-backup"
        tar -C "${repo}/unpacked" -czf "${repo}/dist/leg-${version}-x86_64-unknown-linux-musl.tar.gz" \
            .
        status=0
        output="$(release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages" 2>&1)" || status="$?"
        assert_rc_nonzero "${status}"
        [[ "${output}" == *"expected binary '${name}' missing"* ]] || fail "staging must identify missing ${name}: ${output}"
        [[ ! -e "${repo}/npm-packages" ]] || fail "failed staging must not publish a partial package set"
        mv "${repo}/binary-backup" "${repo}/unpacked/${name}"
    done
)

test_npm_pack_checksums() (
    set -euo pipefail
    local repo version package_dir tarball package_key target _npm_os _npm_cpu archive binary
    local expected actual suffix repository_url
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    repository_url='git+https://github.com/SHUKE-LABS/leg.git'
    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"

    mkdir -p "${repo}/npm-tarballs"
    while read -r package_dir; do
        (cd "${repo}/npm-packages/${package_dir}" && \
            npm pack --ignore-scripts --pack-destination "${repo}/npm-tarballs" >/dev/null)
    done < <(release_npm_package_directories)
    release_npm_write_checksums "${repo}/npm-tarballs" "${repo}/npm-SHA256SUMS"
    (cd "${repo}/npm-tarballs" && release_sha256_check ../npm-SHA256SUMS)
    assert_eq "7" "$(find "${repo}/npm-tarballs" -maxdepth 1 -type f -name '*.tgz' | wc -l | tr -d ' ')" \
        "one npm tarball per package"

    tarball="${repo}/npm-tarballs/shukelabs-leg-${version}.tgz"
    expected="$(printf '%s\n' \
        'package/THIRD_PARTY_NOTICES.txt' \
        'package/bin/leg.js' \
        'package/bin/leg-tui.js' \
        'package/bin/leg-web.js' \
        'package/package.json' | sort)"
    actual="$(tar -tzf "${tarball}" | sort)"
    assert_eq "${expected}" "${actual}" "root npm tarball contains only its three shims, manifest, and notice"
    assert_eq "${repository_url}" \
        "$(tar -xzOf "${tarball}" package/package.json | node -e 'console.log(JSON.parse(require("node:fs").readFileSync(0, "utf8")).repository.url)')" \
        "root npm tarball carries the repository URL"
    while IFS='|' read -r package_key target _npm_os _npm_cpu archive binary; do
        tarball="${repo}/npm-tarballs/shukelabs-leg-${package_key}-${version}.tgz"
        suffix="${binary#leg}"
        expected="$(printf '%s\n' \
            'package/THIRD_PARTY_NOTICES.txt' \
            "package/bin/${binary}" \
            "package/bin/leg-tui${suffix}" \
            "package/bin/leg-web${suffix}" \
            "package/bin/leg-ui-supervisor${suffix}" \
            'package/package.json' | sort)"
        actual="$(tar -tzf "${tarball}" | sort)"
        assert_eq "${expected}" "${actual}" \
            "${package_key} npm tarball contains only its four native binaries, manifest, and notice"
        assert_eq "${repository_url}" \
            "$(tar -xzOf "${tarball}" package/package.json | node -e 'console.log(JSON.parse(require("node:fs").readFileSync(0, "utf8")).repository.url)')" \
            "${package_key} npm tarball carries the repository URL"
    done < <(release_npm_platform_rows)

    release_npm_verify_tarballs "${repo}/npm-tarballs"
    for tarball in "${repo}"/npm-tarballs/*.tgz; do
        tar -xzOf "${tarball}" package/THIRD_PARTY_NOTICES.txt | cmp -s - "${ROOT}/THIRD_PARTY_NOTICES.txt" || \
            fail "${tarball##*/} carries the generated notice"
        ! tar -tzf "${tarball}" | grep -qx 'package/LICENSE' || \
            fail "${tarball##*/} excludes the proprietary LICENSE"
    done

    tarball="${repo}/npm-tarballs/shukelabs-leg-linux-arm-${version}.tgz"
    cp "${tarball}" "${repo}/tarball-backup"
    mkdir "${repo}/repack"
    tar -xzf "${tarball}" -C "${repo}/repack"
    rm "${repo}/repack/package/THIRD_PARTY_NOTICES.txt"
    tar -C "${repo}/repack" -czf "${tarball}" package
    status=0
    release_npm_verify_tarballs "${repo}/npm-tarballs" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    cp "${ROOT}/THIRD_PARTY_NOTICES.txt" "${repo}/repack/package/THIRD_PARTY_NOTICES.txt"
    cp "${ROOT}/LICENSE" "${repo}/repack/package/LICENSE"
    tar -C "${repo}/repack" -czf "${tarball}" package
    status=0
    release_npm_verify_tarballs "${repo}/npm-tarballs" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    cp "${repo}/tarball-backup" "${tarball}"
    release_npm_verify_tarballs "${repo}/npm-tarballs"
)

test_npm_publish_waits_for_registry_visibility() (
    set -euo pipefail
    local repo version delay_requests
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_npm_publish_tarballs_fixture "${repo}" "${version}"
    make_fake_npm_registry "${repo}"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_REGISTRY_STATE="${repo}/state"
    export FAKE_REGISTRY_VERSION="${version}"
    export FAKE_REGISTRY_DELAY_PACKAGE='@shukelabs/leg-linux-x64'

    (
        cd "${repo}"
        release_npm_publish_tarballs "${version}" npm-tarballs https://fake.registry 5 1
    ) >/dev/null
    [[ -f "${repo}/state/@shukelabs_leg-linux-x64.visible" ]] || \
        fail "the delayed platform package is eventually observed as served"
    assert_eq "shukelabs-leg-${version}.tgz" "$(tail -n 1 "${repo}/state/publish.log")" \
        "the root is published after platform readiness"
    delay_requests="$(grep -c '^@shukelabs/leg-linux-x64$' "${repo}/state/requests.log" || true)"
    (( delay_requests >= 3 )) || fail "the delayed package was checked before and after visibility"
)

test_npm_publish_fails_without_publishing_root_when_platform_never_appears() (
    set -euo pipefail
    local repo version output status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_npm_publish_tarballs_fixture "${repo}" "${version}"
    make_fake_npm_registry "${repo}"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_REGISTRY_STATE="${repo}/state"
    export FAKE_REGISTRY_VERSION="${version}"
    export FAKE_REGISTRY_NEVER_PACKAGE='@shukelabs/leg-linux-arm64'

    status=0
    output="$(cd "${repo}" && release_npm_publish_tarballs "${version}" npm-tarballs \
        https://fake.registry 2 1 2>&1)" || status="$?"
    assert_rc_nonzero "${status}"
    [[ "${output}" == *'@shukelabs/leg-linux-arm64'* ]] || \
        fail "timeout names the platform package that never appeared"
    ! grep -F "shukelabs-leg-${version}.tgz" "${repo}/state/publish.log" || \
        fail "the root is not published after a readiness timeout"
)

test_npm_publish_rerun_skips_served_packages() (
    set -euo pipefail
    local repo version output published_count
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_npm_publish_tarballs_fixture "${repo}" "${version}"
    make_fake_npm_registry "${repo}"
    : >"${repo}/state/@shukelabs_leg-linux-x64.published"
    : >"${repo}/state/@shukelabs_leg-darwin-arm64.published"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_REGISTRY_STATE="${repo}/state"
    export FAKE_REGISTRY_VERSION="${version}"

    output="$(cd "${repo}" && release_npm_publish_tarballs "${version}" npm-tarballs \
        https://fake.registry 5 1)"
    [[ "${output}" == *'@shukelabs/leg-linux-x64@0.4.25 is already served'* ]] || \
        fail "a served platform package is skipped on rerun"
    [[ "${output}" == *'@shukelabs/leg-darwin-arm64@0.4.25 is already served'* ]] || \
        fail "each served platform package is skipped on rerun"
    published_count="$(grep -c . "${repo}/state/publish.log")"
    assert_eq 5 "${published_count}" "rerun publishes four missing platforms and the root"
    assert_eq "shukelabs-leg-${version}.tgz" "$(tail -n 1 "${repo}/state/publish.log")" \
        "rerun publishes the root after missing platforms"
    ! grep -F "shukelabs-leg-linux-x64-${version}.tgz" "${repo}/state/publish.log" || \
        fail "the served linux-x64 package is not republished"
    ! grep -F "shukelabs-leg-darwin-arm64-${version}.tgz" "${repo}/state/publish.log" || \
        fail "the served darwin-arm64 package is not republished"
)

test_npm_publish_uses_beta_dist_tag() (
    set -euo pipefail
    local repo version beta_count
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_npm_publish_tarballs_fixture "${repo}" "${version}"
    make_fake_npm_registry "${repo}"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_REGISTRY_STATE="${repo}/state"
    export FAKE_REGISTRY_VERSION="${version}"

    (
        cd "${repo}"
        release_npm_publish_tarballs "${version}" npm-tarballs https://fake.registry 2 0 beta
    ) >/dev/null
    beta_count="$(grep -c -- '--tag beta' "${repo}/state/npm-commands.log")"
    assert_eq 7 "${beta_count}" "every package is published with the beta dist-tag"
)

test_npm_publish_default_has_no_dist_tag() (
    set -euo pipefail
    local repo version status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_fake_npm_registry "${repo}"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_REGISTRY_STATE="${repo}/state"
    export FAKE_REGISTRY_VERSION="${version}"

    status=0
    release_npm_publish_one '@shukelabs/leg' "${version}" "${repo}/package.tgz" https://fake.registry >/dev/null || status="$?"
    assert_eq 1 "${status}" "a successful single-package publish keeps its existing return code"
    ! grep -F -- '--tag' "${repo}/state/npm-commands.log" || \
        fail "the default publish path does not add a dist-tag"
)

test_npm_publish_wait_retries_transient_registry_error() (
    set -euo pipefail
    local repo version
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_npm_publish_tarballs_fixture "${repo}" "${version}"
    make_fake_npm_registry "${repo}"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_REGISTRY_STATE="${repo}/state"
    export FAKE_REGISTRY_VERSION="${version}"
    export FAKE_REGISTRY_ERROR_ONCE_PACKAGE='@shukelabs/leg-linux-x64'

    (
        cd "${repo}"
        release_npm_publish_tarballs "${version}" npm-tarballs https://fake.registry 3 0
    ) >/dev/null
    assert_eq "shukelabs-leg-${version}.tgz" "$(tail -n 1 "${repo}/state/publish.log")" \
        "a transient registry error during the wait still allows the root publish"
)

setup_promotion_fixture() {
    local repo="${1}" npm_latest="${2}" github_latest="${3}" releases="${4}"

    make_fake_npm_registry "${repo}"
    make_fake_promotion_github_cli "${repo}"
    : >"${repo}/gh.log"
    export PATH="${repo}/bin:${PATH}"
    export FAKE_REGISTRY_STATE="${repo}/state"
    export FAKE_REGISTRY_VERSION='0.4.25'
    export FAKE_NPM_LATEST_VERSION="${npm_latest}"
    export FAKE_GH_LOG="${repo}/gh.log"
    export FAKE_GH_LATEST_TAG="${github_latest}"
    export FAKE_GH_RELEASE_TAGS="${releases}"
    export FAKE_GH_STATE="${repo}/gh-latest"
    rm -f "${FAKE_GH_STATE}"
    export FAKE_REGISTRY_AVAILABLE_FILE="${repo}/available"
}

test_promotion_selects_newest_complete_release() (
    set -euo pipefail
    local repo selected
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.23 v0.4.24 $'v0.4.9\nv0.4.24\nv0.4.26'
    make_fake_registry_available "${repo}/available" 0.4.26 0.4.24

    selected="$(release_select_promotion_version owner/repo '' https://fake.registry)"
    assert_eq 0.4.26 "${selected}" "promotion selects the newest complete release"
)

test_promotion_falls_back_from_incomplete_newest_release() (
    set -euo pipefail
    local repo selected
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.23 v0.4.24 $'v0.4.25\nv0.4.24'
    make_fake_registry_available "${repo}/available" 0.4.24

    selected="$(release_select_promotion_version owner/repo '' https://fake.registry)"
    assert_eq 0.4.24 "${selected}" "promotion falls back to the current complete release"
)

test_promotion_skips_incomplete_newest_to_intermediate_complete_release() (
    set -euo pipefail
    local repo selected
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.23 v0.4.24 $'v0.4.26\nv0.4.25\nv0.4.24'
    make_fake_registry_available "${repo}/available" 0.4.25 0.4.24

    selected="$(release_select_promotion_version owner/repo '' https://fake.registry)"
    assert_eq 0.4.25 "${selected}" \
        "promotion skips an incomplete newest release and chooses the intermediate complete one"
)

test_promotion_promotes_explicit_holdback_version() (
    set -euo pipefail
    local repo repo_with_v
    repo="$(mktemp -d)"
    repo_with_v="$(mktemp -d)"
    trap 'rm -rf "${repo}" "${repo_with_v}"' EXIT

    setup_promotion_fixture "${repo}" 0.4.25 v0.4.25 $'v0.4.25\nv0.4.24'
    make_fake_registry_available "${repo}/available" 0.4.24
    release_promote_release owner/repo 0.4.24 https://fake.registry >/dev/null
    grep -F '@shukelabs/leg@0.4.24 latest' "${repo}/state/dist-tag.log" >/dev/null || \
        fail "a named older version moves npm latest"
    grep -F 'release edit v0.4.24' "${repo}/gh.log" | \
        grep -F -- '--prerelease=false --latest' >/dev/null || \
        fail "a named older version moves GitHub Latest"

    setup_promotion_fixture "${repo_with_v}" 0.4.25 v0.4.25 $'v0.4.25\nv0.4.24'
    make_fake_registry_available "${repo_with_v}/available" 0.4.24
    assert_eq 0.4.24 \
        "$(release_select_promotion_version owner/repo v0.4.24 https://fake.registry)" \
        "a named version accepts the leading v"
)

test_npm_dist_tag_version_floor() (
    set -euo pipefail
    local version status

    for version in 11.20.0 12.1.9 10.99.0; do
        status=0
        release_validate_npm_dist_tag_version "${version}" >/dev/null 2>&1 || status="$?"
        assert_rc_nonzero "${status}"
    done
    for version in 11.21.0 11.22.4 12.2.0 13.0.0; do
        release_validate_npm_dist_tag_version "${version}" >/dev/null
    done
)

test_promotion_repairs_npm_when_github_is_already_latest() (
    set -euo pipefail
    local repo
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.23 v0.4.24 $'v0.4.24\nv0.4.23'
    make_fake_registry_available "${repo}/available" 0.4.24

    release_promote_release owner/repo '' https://fake.registry >/dev/null
    grep -F '@shukelabs/leg@0.4.24 latest' "${repo}/state/dist-tag.log" >/dev/null || \
        fail "promotion moves npm latest to the selected version"
    ! grep -F 'release edit' "${repo}/gh.log" || \
        fail "promotion does not rewrite an already-Latest GitHub release"
)

test_promotion_repairs_github_when_npm_is_already_latest() (
    set -euo pipefail
    local repo
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.25 v0.4.24 $'v0.4.25\nv0.4.24'
    make_fake_registry_available "${repo}/available" 0.4.25

    release_promote_release owner/repo '' https://fake.registry >/dev/null
    [[ ! -s "${repo}/state/dist-tag.log" ]] || \
        fail "promotion does not republish an npm version already on latest"
    grep -F 'release edit v0.4.25' "${repo}/gh.log" | \
        grep -F -- '--prerelease=false --latest' >/dev/null || \
        fail "promotion repairs the GitHub Latest release independently"
)

test_promotion_is_idempotent_after_the_target_is_latest() (
    set -euo pipefail
    local repo edit_count dist_tag_count
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.24 v0.4.25 $'v0.4.25\nv0.4.24'
    make_fake_registry_available "${repo}/available" 0.4.25 0.4.24

    release_promote_release owner/repo '' https://fake.registry >/dev/null
    release_promote_release owner/repo '' https://fake.registry >/dev/null
    dist_tag_count="$(grep -c . "${repo}/state/dist-tag.log" || true)"
    edit_count="$(grep -c 'release edit' "${repo}/gh.log" || true)"
    assert_eq 1 "${dist_tag_count}" "repeated promotion does not repeat npm writes"
    assert_eq 0 "${edit_count}" "repeated promotion does not repeat GitHub writes"
)

test_promotion_registry_error_is_safe() (
    set -euo pipefail
    local repo status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.23 v0.4.24 $'v0.4.24'
    make_fake_registry_available "${repo}/available" 0.4.24
    export FAKE_REGISTRY_ERROR_PACKAGE='@shukelabs/leg'

    status=0
    release_promote_release owner/repo '' https://fake.registry >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    [[ ! -e "${repo}/state/dist-tag.log" ]] || fail "registry lookup errors do not move npm latest"
    ! grep -F 'release edit' "${repo}/gh.log" || fail "registry lookup errors do not edit GitHub"
)

test_promotion_explicit_incomplete_version_fails() (
    set -euo pipefail
    local repo status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    setup_promotion_fixture "${repo}" 0.4.24 v0.4.24 $'v0.4.25\nv0.4.24'
    make_fake_registry_available "${repo}/available" 0.4.24

    status=0
    release_promote_release owner/repo v0.4.25 https://fake.registry >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    [[ ! -e "${repo}/state/dist-tag.log" ]] || fail "an incomplete explicit version is not promoted"
    ! grep -F 'release edit' "${repo}/gh.log" || fail "an incomplete explicit version is not edited"
)

# Writes cargo-metadata-shaped JSON for a root crate with one normal, one build,
# and one dev-only dependency. `alpha` takes the license expression under test.
make_notice_fixture() {
    local dir="${1}" alpha_license="${2}" name

    for name in alpha beta devonly; do
        mkdir -p "${dir}/crates/${name}"
        : >"${dir}/crates/${name}/Cargo.toml"
    done
    printf 'alpha MIT text\r\nsecond line\r\n' >"${dir}/crates/alpha/LICENSE-MIT"
    printf 'alpha readme\n' >"${dir}/crates/alpha/README.md"
    printf 'beta Apache text' >"${dir}/crates/beta/LICENSE"
    printf 'devonly MIT text\n' >"${dir}/crates/devonly/LICENSE"
    mkdir -p "${dir}/third-party/vendor"
    printf 'vendor license\n' >"${dir}/third-party/vendor/LICENSE"
    node - "${dir}" "${alpha_license}" >"${dir}/metadata.json" <<'NODE'
const path = require('node:path');
const [, , dir, alphaLicense] = process.argv;
const pkg = (name, license) => ({
  id: `${name}-id`, name, version: '1.0.0', license,
  source: 'registry+https://github.com/rust-lang/crates.io-index',
  manifest_path: path.join(dir, 'crates', name, 'Cargo.toml'),
});
const dep = (name, kind) => ({ pkg: `${name}-id`, dep_kinds: [{ kind, target: null }] });
console.log(JSON.stringify({
  packages: [
    { ...pkg('root', null), source: null, manifest_path: path.join(dir, 'Cargo.toml') },
    pkg('alpha', alphaLicense === 'null' ? null : alphaLicense),
    pkg('beta', 'Apache-2.0'),
    pkg('devonly', 'MIT'),
  ],
  resolve: {
    root: 'root-id',
    nodes: [
      { id: 'root-id', deps: [dep('alpha', null), dep('beta', 'build'), dep('devonly', 'dev')] },
      { id: 'alpha-id', deps: [] },
      { id: 'beta-id', deps: [] },
      { id: 'devonly-id', deps: [] },
    ],
  },
}));
NODE
}

# Prints each expected fragment that is missing from the file; empty on success.
missing_fragments() {
    node - "$@" <<'NODE'
const fs = require('node:fs');
const [, , filePath, ...fragments] = process.argv;
const text = fs.readFileSync(filePath, 'utf8');
for (const fragment of fragments) if (!text.includes(fragment)) console.log(JSON.stringify(fragment));
NODE
}

test_third_party_notices_fixture_rendering() (
    set -euo pipefail
    local dir status license missing
    dir="$(mktemp -d)"
    trap 'rm -rf "${dir}"' EXIT

    make_notice_fixture "${dir}" 'MIT OR (Apache-2.0 AND ISC)'
    release_third_party_notices_render "${dir}/third-party" "${dir}/metadata.json" "${dir}/metadata.json" \
        >"${dir}/notice.txt"
    missing="$(missing_fragments "${dir}/notice.txt" \
        $'Crate: alpha 1.0.0\nLicense: MIT OR (Apache-2.0 AND ISC)\n' \
        $'--- alpha 1.0.0: LICENSE-MIT ---\nalpha MIT text\nsecond line\n' \
        $'Crate: beta 1.0.0\nLicense: Apache-2.0\n' \
        $'--- beta 1.0.0: LICENSE ---\nbeta Apache text\n' \
        $'Bundled material: THIRD_PARTY_LICENSES/vendor/LICENSE\n\nvendor license\n')" || \
        fail "fragment check ran"
    assert_eq "" "${missing}" \
        "normal and build dependency license texts and bundled material are rendered"
    assert_eq "1" "$(grep -c '^Crate: alpha ' "${dir}/notice.txt")" "duplicate metadata inputs are unioned"
    ! grep -Eq 'devonly|alpha readme|root|'$'\r' "${dir}/notice.txt" || \
        fail "dev-only dependency, non-license files, root crate, and CR bytes are excluded"

    for license in null 'GPL-3.0-only' 'MIT OR GPL-3.0-only' 'MIT WITH LLVM-exception' \
        'MIT OR' '(MIT AND)' 'AND MIT' '(MIT OR Apache-2.0' 'MIT)' 'MIT Apache-2.0' '()'; do
        make_notice_fixture "${dir}" "${license}"
        status=0
        release_third_party_notices_render "${dir}/third-party" "${dir}/metadata.json" \
            >/dev/null 2>&1 || status="$?"
        assert_rc_nonzero "${status}" || fail "license '${license}' is rejected"
    done

    make_notice_fixture "${dir}" 'MIT'
    rm "${dir}/crates/alpha/LICENSE-MIT"
    status=0
    release_third_party_notices_render "${dir}/third-party" "${dir}/metadata.json" \
        >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}" || fail "a crate without a license file is rejected"
)

test_third_party_notices_cover_release_graph() (
    set -euo pipefail
    local dir target status missing manifest
    local -a fragments=()
    dir="$(mktemp -d)"
    trap 'rm -rf "${dir}"' EXIT

    release_third_party_notices_generate "${ROOT}" >"${dir}/first.txt"
    release_third_party_notices_generate "${ROOT}" >"${dir}/second.txt"
    cmp -s "${dir}/first.txt" "${dir}/second.txt" || fail "notice generation is reproducible"
    release_third_party_notices_check "${ROOT}"

    # Cross-check the crate set with cargo tree rather than the generator's
    # own cargo metadata walk. Coverage is one-way: cargo metadata's resolve
    # also keeps optional deps named only by weak `dep?/feature` entries
    # (zlib-rs via flate2 today), so the notice may list a few crates that are
    # never compiled.
    while IFS='|' read -r _key target _os _cpu _archive _binary; do
        for manifest in Cargo.toml companions/leg-ui-client/Cargo.toml companions/leg-tui/Cargo.toml companions/leg-web/Cargo.toml; do
            cargo tree --locked --manifest-path "${ROOT}/${manifest}" -e normal,build \
                --target "${target}" --prefix none --format '{p}'
        done
    done < <(release_npm_platform_rows) | awk '$1 !~ /^(leg|leg-image-contract|leg-user-config|leg-ui-client|leg-tui|leg-web)$/ { sub(/^v/, "", $2); print $1, $2 }' | \
        sort -u >"${dir}/expected"
    grep '^Crate: ' "${ROOT}/THIRD_PARTY_NOTICES.txt" | sed 's/^Crate: //' | sort -u >"${dir}/actual"
    [[ -s "${dir}/expected" ]] || fail "cargo tree reported release dependencies"
    assert_eq "" "$(comm -23 "${dir}/expected" "${dir}/actual")" \
        "notice covers every resolved runtime dependency"

    cargo metadata --locked --format-version 1 --manifest-path "${ROOT}/Cargo.toml" >"${dir}/metadata.json"
    cargo metadata --locked --format-version 1 --manifest-path "${ROOT}/companions/Cargo.toml" >"${dir}/companions.json"
    node - "${dir}/metadata.json" "${ROOT}/THIRD_PARTY_NOTICES.txt" "${dir}/actual" \
        "${dir}/companions.json" \
        >"${dir}/unrendered" <<'NODE' || fail "dependency license text check ran"
const fs = require('node:fs');
const path = require('node:path');
const [, , metadataPath, noticePath, cratesPath, companionsPath] = process.argv;
const notice = fs.readFileSync(noticePath, 'utf8');
const packages = [metadataPath, companionsPath].flatMap(file => JSON.parse(fs.readFileSync(file, 'utf8')).packages);
let checked = 0;
for (const line of fs.readFileSync(cratesPath, 'utf8').trim().split('\n')) {
  const [name, version] = line.split(' ');
  const pkg = packages.find((p) => p.name === name && p.version === version);
  if (!pkg) throw new Error(`no cargo metadata package for ${line}`);
  const dir = path.dirname(pkg.manifest_path);
  for (const file of fs.readdirSync(dir)) {
    if (!/^(licen[cs]e|copying|notice|unlicense|copyright)/i.test(file)) continue;
    let text = fs.readFileSync(path.join(dir, file), 'utf8').replace(/\r\n?/g, '\n');
    if (!text.endsWith('\n')) text += '\n';
    checked++;
    if (!notice.includes(`--- ${name} ${version}: ${file} ---\n${text}`)) console.log(`${line}: ${file}`);
  }
}
if (checked === 0) throw new Error('no dependency license files were checked');
NODE
    assert_eq "" "$(cat "${dir}/unrendered")" "every dependency license file is rendered verbatim"

    missing="$(missing_fragments "${ROOT}/THIRD_PARTY_NOTICES.txt" \
        'Crate: crossterm 0.28.1' \
        'License: MIT' \
        'Source: path (vendored crates.io crossterm 0.28.1, patched)' \
        "$(tr -d '\r' <"${ROOT}/companions/crossterm/LICENSE")")" || \
        fail "crossterm notice fragment check ran"
    assert_eq "" "${missing}" "notice includes crossterm 0.28.1 MIT license text"

    while IFS= read -r file; do
        fragments+=("Bundled material: ${file#"${ROOT}/"}"$'

'"$(cat "${file}")"$'
')
    done < <(find "${ROOT}/THIRD_PARTY_LICENSES" -type f | sort)
    (( ${#fragments[@]} > 0 )) || fail "THIRD_PARTY_LICENSES has material"
    missing="$(missing_fragments "${ROOT}/THIRD_PARTY_NOTICES.txt" "${fragments[@]}")" || \
        fail "fragment check ran"
    assert_eq "" "${missing}" "notice embeds all THIRD_PARTY_LICENSES material"
    missing="$(missing_fragments "${ROOT}/THIRD_PARTY_NOTICES.txt" "$(cat "${ROOT}/LICENSE")")" || \
        fail "fragment check ran"
    [[ -n "${missing}" ]] || fail "notice excludes the proprietary repository LICENSE"

    cp "${ROOT}/THIRD_PARTY_NOTICES.txt" "${dir}/stale.txt"
    printf 'stale\n' >>"${dir}/stale.txt"
    status=0
    release_third_party_notices_check "${ROOT}" "${dir}/stale.txt" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}" || fail "stale notice is rejected"
)

test_web_trial_notices_cover_companion_graph() (
    set -euo pipefail
    local dir target manifest
    dir="$(mktemp -d)"
    trap 'rm -rf "${dir}"' EXIT
    target="$(rustc -vV | sed -n 's/^host: //p')"

    release_web_trial_notices_generate "${target}" >"${dir}/first.txt"
    release_web_trial_notices_generate "${target}" >"${dir}/second.txt"
    cmp -s "${dir}/first.txt" "${dir}/second.txt" || fail "Web notice generation is reproducible"
    grep -q '^THIRD-PARTY NOTICES FOR leg Web trial bundle$' "${dir}/first.txt" || \
        fail "Web notice identifies its bundle"
    grep -q '^Crate: axum ' "${dir}/first.txt" || fail "Web notice includes the HTTP host dependency"

    for manifest in Cargo.toml companions/leg-ui-client/Cargo.toml companions/leg-web/Cargo.toml; do
        cargo tree --locked --manifest-path "${ROOT}/${manifest}" -e normal,build \
            --target "${target}" --prefix none --format '{p}'
    done | awk '$1 !~ /^(leg|leg-image-contract|leg-user-config|leg-web|leg-ui-client)$/ { sub(/^v/, "", $2); print $1, $2 }' \
        | sort -u >"${dir}/expected"
    grep '^Crate: ' "${dir}/first.txt" | sed 's/^Crate: //' | sort -u >"${dir}/actual"
    assert_eq "" "$(comm -23 "${dir}/expected" "${dir}/actual")" \
        "Web notice covers core, host, and supervisor dependency graphs"

    release_tui_trial_notices_generate "${target}" >"${dir}/tui.txt"
    grep -q '^THIRD-PARTY NOTICES FOR leg TUI trial bundle$' "${dir}/tui.txt" || \
        fail "TUI reference notice identifies its bundle"
    grep -q '^Crate: crossterm ' "${dir}/tui.txt" || \
        fail "TUI reference notice includes terminal dependencies"
)

# The refusals of the iOS archive script come before it needs any Apple tool.
test_ios_archive_refuses_incomplete_inputs() (
    set -euo pipefail
    local dir script output status
    dir="$(mktemp -d)"
    trap 'rm -rf "${dir}"' EXIT
    unset LEGHOST_TEAM_ID LEGHOST_PROFILE LEGHOST_KEYCHAIN LEGHOST_ASC_KEY_ID LEGHOST_ASC_ISSUER_ID

    refuses() {
        local expected="$1"
        shift
        status=0
        output="$(bash "${script}" --output "${dir}/out" "$@" 2>&1)" || status="$?"
        assert_eq 2 "${status}" "archive-release.sh $* is refused"
        [[ "${output}" == *"${expected}"* ]] || fail "archive-release.sh $* says '${expected}': ${output}"
        [[ ! -e "${dir}/out" ]] || fail "a refused archive writes nothing"
    }

    script="${ROOT}/ios/scripts/archive-release.sh"
    refuses "unknown option --nope" --nope
    refuses "ten character team ID" --profile p
    refuses "App Store profile" --team ABCDE12345
    refuses "--upload needs a signed archive" --unsigned --upload
    refuses "LEGHOST_ASC_KEY_ID" --team ABCDE12345 --profile p --upload

    git init -q "${dir}/repo"
    mkdir -p "${dir}/repo/ios/scripts"
    cp "${script}" "${dir}/repo/ios/scripts/"
    git -C "${dir}/repo" add .
    git -C "${dir}/repo" -c user.name=t -c user.email=t@example.invalid commit -qm one
    git -C "${dir}/repo" -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m two
    git clone -q --depth 1 "file://${dir}/repo" "${dir}/shallow"
    script="${dir}/shallow/ios/scripts/archive-release.sh"
    refuses "the checkout is shallow" --unsigned
    touch "${dir}/repo/stray"
    script="${dir}/repo/ios/scripts/archive-release.sh"
    refuses "the checkout has changes" --unsigned
)

test_ish_mobile_notices_use_the_given_source() (
    set -euo pipefail
    local dir target
    dir="$(mktemp -d)"
    trap 'rm -rf "${dir}"' EXIT
    target=i686-unknown-linux-musl
    git -C "${ROOT}" archive HEAD | tar -x -C "${dir}"
    bash "${ROOT}/scripts/release.sh" ish-mobile-notices "${target}" "${dir}" >"${dir}/first.txt"
    bash "${ROOT}/scripts/release.sh" ish-mobile-notices "${target}" "${dir}" >"${dir}/second.txt"
    cmp -s "${dir}/first.txt" "${dir}/second.txt" || fail "iOS guest notice generation is reproducible"
    grep -q '^THIRD-PARTY NOTICES FOR leg iOS guest bundle$' "${dir}/first.txt" || \
        fail "iOS guest notice identifies its bundle"
    grep -q '^Crate: crossterm ' "${dir}/first.txt" || fail "iOS guest notice includes terminal dependencies"
    grep -q '^Crate: axum ' "${dir}/first.txt" || fail "iOS guest notice includes the leg-web dependencies"
    rm -r "${dir}/companions/leg-tui"
    ! bash "${ROOT}/scripts/release.sh" ish-mobile-notices "${target}" "${dir}" >/dev/null 2>&1 || \
        fail "iOS guest notice reads the given source"
)

tests=(
    test_ish_bundle_is_reproducible_and_verified
    test_ish_bundle_rejects_wrong_binaries
    test_ish_mobile_bundle_is_reproducible_and_verified
    test_ish_mobile_bundle_rejects_wrong_inputs
    test_ish_elf_validation
    test_ish_version_output_check
    test_manifest_and_lockfile_version_reads
    test_verify_tag_matches_manifest
    test_release_bump_rules
    test_first_release_uses_current_manifest_version
    test_first_release_commits_generated_changelog_after_tag
    test_feature_release_updates_manifest_and_lockfile
    test_patch_release_updates_manifest_and_lockfile
    test_release_workflow_pushes_the_branch_and_the_tag_atomically
    test_release_workflow_uses_registry_and_release_guards
    test_release_workflow_separates_promotion_triggers
    test_release_readme_documents_registry_recovery
    test_release_github_release_guard_reuses_published_and_cleans_drafts
    test_atomic_push_leaves_neither_the_commit_nor_the_tag
    test_release_skips_a_tag_that_exists_outside_head_history
    test_release_notes_cover_every_commit_since_the_last_merged_tag
    test_changelog_groups_tags_and_filters_skip_ci_commits
    test_release_notes_cover_only_requested_tag
    test_changelog_writes_idempotently_and_preserves_existing_file_on_error
    test_changelog_without_release_tags
    test_npm_platform_matrix_and_staging
    test_npm_staging_rejects_incomplete_archives
    test_npm_pack_checksums
    test_npm_publish_waits_for_registry_visibility
    test_npm_publish_fails_without_publishing_root_when_platform_never_appears
    test_npm_publish_rerun_skips_served_packages
    test_npm_publish_uses_beta_dist_tag
    test_npm_publish_default_has_no_dist_tag
    test_npm_publish_wait_retries_transient_registry_error
    test_promotion_selects_newest_complete_release
    test_promotion_falls_back_from_incomplete_newest_release
    test_promotion_skips_incomplete_newest_to_intermediate_complete_release
    test_promotion_promotes_explicit_holdback_version
    test_npm_dist_tag_version_floor
    test_promotion_repairs_npm_when_github_is_already_latest
    test_promotion_repairs_github_when_npm_is_already_latest
    test_promotion_is_idempotent_after_the_target_is_latest
    test_promotion_registry_error_is_safe
    test_promotion_explicit_incomplete_version_fails
    test_third_party_notices_fixture_rendering
    test_third_party_notices_cover_release_graph
    test_web_trial_notices_cover_companion_graph
    test_ish_mobile_notices_use_the_given_source
    test_ios_archive_refuses_incomplete_inputs
)

for test_name in "${tests[@]}"; do
    "${test_name}"
    printf 'ok - %s\n' "${test_name}"
done
printf 'release tests: %s passed\n' "${#tests[@]}"
