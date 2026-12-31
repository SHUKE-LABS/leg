#!/usr/bin/env bash
#
# leg release helpers. The functions are intentionally sourceable so the
# release workflow and the focused shell tests exercise the same code path.

set -euo pipefail

release_version_regex() {
    printf '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
}

release_tag_regex() {
    printf '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
}

release_validate_version() {
    local version="${1:-}"

    [[ "${version}" =~ $(release_version_regex) ]] || {
        printf "release: invalid version '%s'\n" "${version}" >&2
        return 1
    }
}

release_validate_tag() {
    local tag="${1:-}"

    [[ "${tag}" =~ $(release_tag_regex) ]] || {
        printf "release: invalid release tag '%s'\n" "${tag}" >&2
        return 1
    }
    release_validate_version "${tag#v}"
}

release_is_valid_tag() {
    release_validate_tag "${1:-}" >/dev/null 2>&1
}

release_tags_desc() {
    local tag="" tag_list=""

    tag_list="$(git tag --merged HEAD --list 'v*' --sort=-version:refname)" || return 1
    while IFS= read -r tag; do
        release_is_valid_tag "${tag}" || continue
        printf '%s\n' "${tag}"
    done <<< "${tag_list}"
}

release_latest_tag() {
    local tag="" tag_list=""

    tag_list="$(release_tags_desc)" || return 1
    while IFS= read -r tag; do
        [[ -n "${tag}" ]] || continue
        printf '%s\n' "${tag}"
        return 0
    done <<< "${tag_list}"
    return 0
}

release_head_tag() {
    local tag="" tag_list=""

    tag_list="$(git tag --points-at HEAD --list 'v*' --sort=-version:refname)" || return 1
    while IFS= read -r tag; do
        release_is_valid_tag "${tag}" || continue
        printf '%s\n' "${tag}"
        return 0
    done <<< "${tag_list}"
    return 0
}

release_head_subject() {
    git log -1 --format=%s HEAD
}

release_commit_type_for_subject() {
    local subject="${1:-}" regex='^([[:alpha:]]+)(\([^)]+\))?(!)?:[[:space:]]*.+$'

    if [[ "${subject}" =~ ${regex} ]]; then
        printf '%s\n' "${BASH_REMATCH[1],,}"
        return 0
    fi

    printf 'other\n'
}

release_bump_kind_for_subject() {
    local subject="${1:-}" type=""
    type="$(release_commit_type_for_subject "${subject}")"

    if [[ "${type}" == 'feat' ]]; then
        printf 'minor\n'
    else
        printf 'patch\n'
    fi
}

release_next_version() {
    local latest_tag="${1:-}" bump_kind="${2:-patch}"
    local version="0.0.0" major="" minor="" patch=""

    if [[ -n "${latest_tag}" ]]; then
        release_validate_tag "${latest_tag}" || return 1
        version="${latest_tag#v}"
    fi

    IFS=. read -r major minor patch <<< "${version}"
    major=$((10#${major}))
    minor=$((10#${minor}))
    patch=$((10#${patch}))

    case "${bump_kind}" in
        minor)
            minor=$((minor + 1))
            patch=0
            ;;
        patch)
            patch=$((patch + 1))
            ;;
        *)
            printf "release: unsupported bump kind '%s'\n" "${bump_kind}" >&2
            return 1
            ;;
    esac

    printf '%s.%s.%s\n' "${major}" "${minor}" "${patch}"
}

release_next_tag() {
    local latest_tag="${1:-}" bump_kind="${2:-patch}" version=""
    version="$(release_next_version "${latest_tag}" "${bump_kind}")" || return 1
    printf 'v%s\n' "${version}"
}

release_manifest_version() {
    local manifest_path="${1:-Cargo.toml}"

    [[ -f "${manifest_path}" ]] || {
        printf "release: manifest not found '%s'\n" "${manifest_path}" >&2
        return 1
    }

    awk '
        BEGIN { in_package = 0; found = 0 }
        /^\[package\][[:space:]]*$/ { in_package = 1; next }
        /^\[/ && $0 !~ /^\[package\][[:space:]]*$/ { in_package = 0 }
        in_package && /^version[[:space:]]*=[[:space:]]*"/ {
            line = $0
            sub(/^[^"]*"/, "", line)
            sub(/".*$/, "", line)
            print line
            found = 1
            exit
        }
        END { if (!found) exit 1 }
    ' "${manifest_path}"
}

release_lockfile_version() {
    local lockfile_path="${1:-Cargo.lock}"

    [[ -f "${lockfile_path}" ]] || {
        printf "release: lockfile not found '%s'\n" "${lockfile_path}" >&2
        return 1
    }

    awk '
        BEGIN { in_package = 0; is_leg = 0; found = 0 }
        /^\[\[package\]\]$/ {
            in_package = 1
            is_leg = 0
            next
        }
        in_package && /^name[[:space:]]*=[[:space:]]*"leg"[[:space:]]*$/ {
            is_leg = 1
            next
        }
        in_package && is_leg && /^version[[:space:]]*=[[:space:]]*"/ {
            line = $0
            sub(/^[^"]*"/, "", line)
            sub(/".*$/, "", line)
            print line
            found = 1
            exit
        }
        /^\[/ && $0 !~ /^\[\[package\]\]$/ {
            in_package = 0
            is_leg = 0
        }
        END { if (!found) exit 1 }
    ' "${lockfile_path}"
}

# Fail closed when the tag driving a release does not match what's actually
# checked into Cargo.toml/Cargo.lock, rather than trusting the tag alone.
release_verify_tag_matches_manifest() {
    local tag="${1:-}" manifest_path="${2:-Cargo.toml}" lockfile_path="${3:-Cargo.lock}"
    local expected_version="" manifest_version="" lockfile_version=""

    release_validate_tag "${tag}" || return 1
    expected_version="${tag#v}"
    manifest_version="$(release_manifest_version "${manifest_path}")" || return 1
    lockfile_version="$(release_lockfile_version "${lockfile_path}")" || return 1

    [[ "${manifest_version}" == "${expected_version}" ]] || {
        printf "release: tag '%s' does not match manifest version '%s'\n" \
            "${tag}" "${manifest_version}" >&2
        return 1
    }
    [[ "${lockfile_version}" == "${expected_version}" ]] || {
        printf "release: tag '%s' does not match lockfile version '%s'\n" \
            "${tag}" "${lockfile_version}" >&2
        return 1
    }
}

release_set_manifest_version() {
    local version="${1:-}" manifest_path="${2:-Cargo.toml}" temporary_path=""

    release_validate_version "${version}" || return 1
    [[ -f "${manifest_path}" ]] || {
        printf "release: manifest not found '%s'\n" "${manifest_path}" >&2
        return 1
    }

    temporary_path="$(mktemp "${manifest_path}.XXXXXX")" || return 1
    if ! cp -p -- "${manifest_path}" "${temporary_path}"; then
        rm -f -- "${temporary_path}"
        printf "release: cannot stage manifest '%s'\n" "${manifest_path}" >&2
        return 1
    fi
    if ! awk -v new_version="${version}" '
        BEGIN { in_package = 0; replaced = 0 }
        /^\[package\][[:space:]]*$/ {
            in_package = 1
            print
            next
        }
        /^\[/ && $0 !~ /^\[package\][[:space:]]*$/ { in_package = 0 }
        in_package && /^version[[:space:]]*=[[:space:]]*"/ {
            sub(/"[^"]*"/, "\"" new_version "\"")
            print
            replaced = 1
            next
        }
        { print }
        END { if (!replaced) exit 1 }
    ' "${manifest_path}" >"${temporary_path}"; then
        rm -f "${temporary_path}"
        printf "release: package version not found in '%s'\n" "${manifest_path}" >&2
        return 1
    fi

    if cmp -s "${temporary_path}" "${manifest_path}"; then
        rm -f "${temporary_path}"
    else
        mv -- "${temporary_path}" "${manifest_path}"
    fi
}

release_set_lockfile_version() {
    local version="${1:-}" lockfile_path="${2:-Cargo.lock}" temporary_path=""

    release_validate_version "${version}" || return 1
    [[ -f "${lockfile_path}" ]] || {
        printf "release: lockfile not found '%s'\n" "${lockfile_path}" >&2
        return 1
    }

    temporary_path="$(mktemp "${lockfile_path}.XXXXXX")" || return 1
    if ! cp -p -- "${lockfile_path}" "${temporary_path}"; then
        rm -f -- "${temporary_path}"
        printf "release: cannot stage lockfile '%s'\n" "${lockfile_path}" >&2
        return 1
    fi
    if ! awk -v new_version="${version}" '
        BEGIN { in_package = 0; is_leg = 0; replaced = 0 }
        /^\[\[package\]\]$/ {
            in_package = 1
            is_leg = 0
            print
            next
        }
        in_package && /^name[[:space:]]*=[[:space:]]*"leg"[[:space:]]*$/ {
            is_leg = 1
            print
            next
        }
        in_package && is_leg && /^version[[:space:]]*=[[:space:]]*"/ {
            sub(/"[^"]*"/, "\"" new_version "\"")
            print
            replaced = 1
            is_leg = 0
            next
        }
        /^\[/ && $0 !~ /^\[\[package\]\]$/ {
            in_package = 0
            is_leg = 0
        }
        { print }
        END { if (!replaced) exit 1 }
    ' "${lockfile_path}" >"${temporary_path}"; then
        rm -f "${temporary_path}"
        printf "release: leg package not found in '%s'\n" "${lockfile_path}" >&2
        return 1
    fi

    if cmp -s "${temporary_path}" "${lockfile_path}"; then
        rm -f "${temporary_path}"
    else
        mv -- "${temporary_path}" "${lockfile_path}"
    fi
}

release_update_version_files() {
    local version="${1:-}" manifest_path="${2:-Cargo.toml}" lockfile_path="${3:-Cargo.lock}"

    release_set_manifest_version "${version}" "${manifest_path}" || return 1
    release_set_lockfile_version "${version}" "${lockfile_path}"
}

# A tag that exists in the repository but not in HEAD's history is an orphan:
# a release run pushed the tag while its branch push was rejected. Releases
# never delete or move a tag, so the version moves on to the next free patch
# number and the skipped tag is reported on stderr.
release_tag_exists_outside_head() {
    local tag="${1:-}"

    git rev-parse --verify --quiet "refs/tags/${tag}" >/dev/null || return 1
    if git merge-base --is-ancestor "refs/tags/${tag}^{commit}" HEAD 2>/dev/null; then
        return 1
    fi
    return 0
}

release_next_free_tag() {
    local candidate="${1:-}" version="" major="" minor="" patch="" skipped=""

    release_validate_tag "${candidate}" || return 1

    while release_tag_exists_outside_head "${candidate}"; do
        skipped="${candidate}"
        version="${candidate#v}"
        IFS=. read -r major minor patch <<< "${version}"
        major=$((10#${major}))
        minor=$((10#${minor}))
        patch=$((10#${patch}))
        patch=$((patch + 1))
        candidate="v${major}.${minor}.${patch}"
        printf "release: tag '%s' already exists away from HEAD; using '%s' instead\n" \
            "${skipped}" "${candidate}" >&2
    done

    printf '%s\n' "${candidate}"
}

release_create_tag() {
    local current_tag="" latest_tag="" subject="" bump_kind="" next_tag="" version=""
    local diff_status=0

    current_tag="$(release_head_tag)" || return 1
    if [[ -n "${current_tag}" ]]; then
        release_verify_tag_matches_manifest "${current_tag}" || return 1
        printf '%s\n' "${current_tag}"
        return 0
    fi

    latest_tag="$(release_latest_tag)" || return 1
    if [[ -n "${latest_tag}" ]]; then
        subject="$(release_head_subject)" || return 1
        bump_kind="$(release_bump_kind_for_subject "${subject}")" || return 1
        next_tag="$(release_next_tag "${latest_tag}" "${bump_kind}")" || return 1
    else
        # Preserve the crate's current version for the first release.
        version="$(release_manifest_version)" || return 1
        release_validate_version "${version}" || return 1
        next_tag="v${version}"
    fi

    # A tag left behind by a rejected push must not block the release: take
    # the next free patch number and report the skipped tag on stderr.
    next_tag="$(release_next_free_tag "${next_tag}")" || return 1
    version="${next_tag#v}"

    if git rev-parse --verify --quiet "refs/tags/${next_tag}" >/dev/null; then
        printf "release: tag '%s' already exists in this repository\n" "${next_tag}" >&2
        return 1
    fi

    release_update_version_files "${version}" || return 1
    if git diff --quiet -- Cargo.toml Cargo.lock; then
        :
    else
        diff_status=$?
        if (( diff_status != 1 )); then
            return "${diff_status}"
        fi
        git add Cargo.toml Cargo.lock || return 1
        git commit -m "chore(release): ${next_tag} [skip ci]" >/dev/null || return 1
    fi

    release_verify_tag_matches_manifest "${next_tag}" || return 1
    git tag "${next_tag}" HEAD || return 1
    printf '%s\n' "${next_tag}"
}

release_changelog_bucket_for_subject() {
    local subject="${1:-}" type=""
    type="$(release_commit_type_for_subject "${subject}")"

    case "${type}" in
        feat)
            printf 'Features\n'
            ;;
        fix)
            printf 'Fixes\n'
            ;;
        refactor)
            printf 'Refactors\n'
            ;;
        perf)
            printf 'Performance\n'
            ;;
        docs)
            printf 'Docs\n'
            ;;
        *)
            printf 'Other Changes\n'
            ;;
    esac
}

release_render_changelog_section() {
    local title="${1:-}" body="${2:-}"

    [[ -n "${body}" ]] || return 0
    printf '### %s\n%s\n' "${title}" "${body}"
}

release_changelog_group_body() {
    local previous_tag="${1:-}" first_tag="${2:-}" last_tag="${3:-}"
    local subject="" log_output=""
    local features="" fixes="" refactors="" performance="" docs="" other=""
    local -a log_args=()

    if [[ -n "${previous_tag}" ]]; then
        log_args=("${previous_tag}..${first_tag}")
    else
        # Excluding parent commits with ^@ still includes a root commit.
        log_args=("${first_tag}" --not "${last_tag}^@")
    fi

    log_output="$(git log --reverse --format=%s "${log_args[@]}")" || return 1
    while IFS= read -r subject; do
        [[ -n "${subject}" ]] || continue
        case "${subject}" in
            *'[skip ci]'*)
                continue
                ;;
        esac
        case "$(release_changelog_bucket_for_subject "${subject}")" in
            Features)
                features+="- ${subject}"$'\n'
                ;;
            Fixes)
                fixes+="- ${subject}"$'\n'
                ;;
            Refactors)
                refactors+="- ${subject}"$'\n'
                ;;
            Performance)
                performance+="- ${subject}"$'\n'
                ;;
            Docs)
                docs+="- ${subject}"$'\n'
                ;;
            *)
                other+="- ${subject}"$'\n'
                ;;
        esac
    done <<< "${log_output}"

    release_render_changelog_section "Features" "${features}"
    release_render_changelog_section "Fixes" "${fixes}"
    release_render_changelog_section "Refactors" "${refactors}"
    release_render_changelog_section "Performance" "${performance}"
    release_render_changelog_section "Docs" "${docs}"
    release_render_changelog_section "Other Changes" "${other}"
}

release_changelog_group() {
    local previous_tag="${1:-}" first_tag="${2:-}" last_tag="${3:-}" release_date="${4:-}"
    local body=""

    body="$(release_changelog_group_body "${previous_tag}" "${first_tag}" "${last_tag}")" || return 1
    [[ -n "${body}" ]] || return 0

    if [[ "${first_tag}" == "${last_tag}" ]]; then
        printf '\n## %s (%s)\n\n%s\n' "${first_tag}" "${release_date}" "${body}"
    else
        printf '\n## %s … %s (%s)\n\n%s\n' "${first_tag}" "${last_tag}" "${release_date}" "${body}"
    fi
}

release_previous_tag() {
    local target_tag="${1:-}" tag="" tag_list=""

    release_validate_tag "${target_tag}" || return 1
    if ! git rev-parse --verify --quiet "${target_tag}^{commit}" >/dev/null; then
        printf "release: tag '%s' is not present\n" "${target_tag}" >&2
        return 1
    fi

    tag_list="$(git tag --merged "${target_tag}^{commit}" --list 'v*' --sort=-version:refname)" \
        || return 1
    while IFS= read -r tag; do
        release_is_valid_tag "${tag}" || continue
        [[ "${tag}" == "${target_tag}" ]] && continue
        printf '%s\n' "${tag}"
        return 0
    done <<< "${tag_list}"
    return 0
}

release_generate_release_notes() {
    local tag="${1:-}" previous_tag="" release_date="" body=""

    release_validate_tag "${tag}" || return 1
    previous_tag="$(release_previous_tag "${tag}")" || return 1
    release_date="$(git log -1 --format=%cs "${tag}^{commit}")" || return 1
    body="$(release_changelog_group_body "${previous_tag}" "${tag}" "${tag}")" || return 1

    printf '## %s (%s)\n\n' "${tag}" "${release_date}"
    if [[ -n "${body}" ]]; then
        printf '%s\n' "${body}"
    else
        printf 'No notable changes.\n'
    fi
}

release_changelog_preamble() {
    cat <<'EOF'
# Changelog

All notable changes to this project are recorded here.

Releases are created automatically from merges to `main`; commit subjects
determine the version bump. See the [README](README.md#install).

_Generated from release tags with `bash scripts/release.sh generate-changelog`._
EOF
}

release_changelog_document() {
    local tag="" tag_date="" group_first="" group_last="" group_date="" any_tag=0
    local tag_list=""

    tag_list="$(release_tags_desc)" || return 1
    release_changelog_preamble

    while IFS= read -r tag; do
        [[ -n "${tag}" ]] || continue
        tag_date="$(git log -1 --format=%cs "${tag}^{commit}")" || return 1

        if [[ -n "${group_first}" && "${tag_date}" == "${group_date}" ]]; then
            group_last="${tag}"
            continue
        fi
        if [[ -n "${group_first}" ]]; then
            release_changelog_group "${tag}" "${group_first}" "${group_last}" "${group_date}" \
                || return 1
        fi
        any_tag=1
        group_first="${tag}"
        group_last="${tag}"
        group_date="${tag_date}"
    done <<< "${tag_list}"

    if [[ -n "${group_first}" ]]; then
        release_changelog_group "" "${group_first}" "${group_last}" "${group_date}" || return 1
    fi

    if (( any_tag == 0 )); then
        printf '\nNo release tags yet.\n'
    fi
}

release_generate_changelog() {
    local output_path="${1:-CHANGELOG.md}" temporary_path=""

    if [[ "${output_path}" == "-" ]]; then
        release_changelog_document || return 1
        return 0
    fi

    temporary_path="$(mktemp "${output_path}.XXXXXX")" || return 1
    if [[ -f "${output_path}" ]]; then
        if ! cp -p -- "${output_path}" "${temporary_path}"; then
            rm -f -- "${temporary_path}"
            printf "release: cannot read existing changelog '%s'\n" "${output_path}" >&2
            return 1
        fi
    elif ! chmod "$(printf '%o' "$(( 0666 & ~0$(umask) ))")" "${temporary_path}"; then
        rm -f -- "${temporary_path}"
        return 1
    fi

    if ! release_changelog_document >"${temporary_path}"; then
        rm -f -- "${temporary_path}"
        printf "release: failed to generate changelog for '%s'\n" "${output_path}" >&2
        return 1
    fi

    if ! mv -- "${temporary_path}" "${output_path}"; then
        rm -f -- "${temporary_path}"
        printf "release: failed to replace changelog '%s'\n" "${output_path}" >&2
        return 1
    fi
}

# Keep the npm package matrix next to the Rust target matrix. The fields are
# package directory, Rust target, npm os, npm cpu, archive type, and binary
# filename. The release workflow consumes the same rows through the staging
# and validation functions below.
release_npm_platform_rows() {
    printf '%s\n' \
        'linux-x64|x86_64-unknown-linux-musl|linux|x64|tar.gz|leg' \
        'linux-arm64|aarch64-unknown-linux-musl|linux|arm64|tar.gz|leg' \
        'linux-arm|armv7-unknown-linux-musleabihf|linux|arm|tar.gz|leg' \
        'darwin-x64|x86_64-apple-darwin|darwin|x64|tar.gz|leg' \
        'darwin-arm64|aarch64-apple-darwin|darwin|arm64|tar.gz|leg' \
        'win32-x64|x86_64-pc-windows-msvc|win32|x64|zip|leg.exe'
}

release_npm_package_directories() {
    printf 'leg\n'
    while IFS='|' read -r package_key _target _os _cpu _archive _binary; do
        printf 'leg-%s\n' "${package_key}"
    done < <(release_npm_platform_rows)
}

release_github_published_release_state() {
    local repository="${1:-}" tag="${2:-}" response_path="" error_path=""
    local gh_status=0 http_status=""

    [[ -n "${repository}" && -n "${tag}" ]] || {
        printf 'release: GitHub release lookup requires a repository and tag\n' >&2
        return 2
    }
    response_path="$(mktemp)" || return 2
    error_path="$(mktemp)" || {
        rm -f -- "${response_path}"
        return 2
    }
    gh api --include "repos/${repository}/releases/tags/${tag}" \
        >"${response_path}" 2>"${error_path}" || gh_status="$?"
    http_status="$(awk '$1 ~ /^HTTP\// { print $2; exit }' "${response_path}")"

    rm -f -- "${response_path}"
    case "${http_status}" in
        200)
            rm -f -- "${error_path}"
            return 0
            ;;
        404)
            rm -f -- "${error_path}"
            return 1
            ;;
    esac

    cat "${error_path}" >&2
    rm -f -- "${error_path}"
    if [[ -n "${http_status}" ]]; then
        printf "release: GitHub release lookup for '%s' returned HTTP %s\n" \
            "${tag}" "${http_status}" >&2
    elif (( gh_status != 0 )); then
        printf "release: GitHub release lookup for '%s' failed\n" "${tag}" >&2
    else
        printf "release: GitHub release lookup for '%s' returned no HTTP status\n" "${tag}" >&2
    fi
    return 2
}

release_github_delete_tag_drafts() {
    local repository="${1:-}" tag="${2:-}" draft_ids="" release_id=""

    [[ -n "${repository}" && -n "${tag}" ]] || {
        printf 'release: deleting GitHub release drafts requires a repository and tag\n' >&2
        return 1
    }
    draft_ids="$(gh api --paginate "repos/${repository}/releases?per_page=100" \
        --jq ".[] | select(.tag_name == \"${tag}\" and .draft == true) | .id")" || return 1
    while IFS= read -r release_id; do
        [[ -n "${release_id}" ]] || continue
        gh api --method DELETE "repos/${repository}/releases/${release_id}" >/dev/null || return 1
        printf "release: removed incomplete GitHub release draft %s for '%s'\n" \
            "${release_id}" "${tag}"
    done <<< "${draft_ids}"
}

# Return 0 when a published release exists, 10 when a fresh release should be
# created, and 2 for an API failure. Drafts are safe to remove only after the
# published-tag lookup has returned 404.
release_github_prepare_release() {
    local repository="${1:-}" tag="${2:-}" state=0

    release_github_published_release_state "${repository}" "${tag}" || state="$?"
    case "${state}" in
        0)
            return 0
            ;;
        1)
            release_github_delete_tag_drafts "${repository}" "${tag}" || return 2
            return 10
            ;;
        *)
            return "${state}"
            ;;
    esac
}

release_repo_root() {
    local release_script_path="${BASH_SOURCE[0]}"

    (cd -- "$(dirname -- "${release_script_path}")/.." && pwd)
}

release_npm_shim_path() {
    printf '%s/packaging/npm/%s.js\n' "$(release_repo_root)" "${1:-leg}"
}

release_npm_commands() {
    printf '%s\n' leg leg-tui leg-web
}

release_npm_registry_http_status() {
    local package_name="${1:-}" version="${2:-}"
    local registry_url="${3:-https://registry.npmjs.org}" request_timeout="${RELEASE_NPM_REQUEST_TIMEOUT_SECONDS:-10}"
    local status=""

    release_validate_version "${version}" || return 2
    [[ -n "${package_name}" ]] || {
        printf 'release: npm package name is required for registry lookup\n' >&2
        return 2
    }
    [[ "${request_timeout}" =~ ^[1-9][0-9]*$ ]] || {
        printf "release: invalid npm registry request timeout '%s'\n" "${request_timeout}" >&2
        return 2
    }
    command -v curl >/dev/null 2>&1 || {
        printf 'release: curl is required for npm registry lookups\n' >&2
        return 2
    }

    status="$(curl --connect-timeout "${request_timeout}" --max-time "${request_timeout}" \
        --location --silent --show-error --output /dev/null --write-out '%{http_code}' \
        "${registry_url%/}/${package_name}/${version}")" || {
        printf "release: npm registry lookup for '%s@%s' failed\n" \
            "${package_name}" "${version}" >&2
        return 3
    }
    printf '%s\n' "${status}"
}

# Keep this helper's return contract stable for the publish path: a network
# error is indistinguishable from an unavailable version here, so the existing
# retry/wait behavior remains unchanged. Promotion uses the strict companion
# below and must not turn a registry outage into a downgrade.
release_npm_package_available() {
    local package_name="${1:-}" version="${2:-}"
    local registry_url="${3:-https://registry.npmjs.org}" status="" lookup_status=0

    status="$(release_npm_registry_http_status "${package_name}" "${version}" "${registry_url}")" \
        || lookup_status="$?"
    if (( lookup_status == 3 )); then
        status='000'
    elif (( lookup_status != 0 )); then
        return "${lookup_status}"
    fi
    [[ "${status}" == '200' ]]
}

release_npm_package_available_strict() {
    local package_name="${1:-}" version="${2:-}"
    local registry_url="${3:-https://registry.npmjs.org}" status="" lookup_status=0

    status="$(release_npm_registry_http_status "${package_name}" "${version}" "${registry_url}")" \
        || lookup_status="$?"
    if (( lookup_status != 0 )); then
        printf "release: strict npm registry lookup for '%s@%s' failed\n" \
            "${package_name}" "${version}" >&2
        return 2
    fi
    case "${status}" in
        200)
            return 0
            ;;
        404)
            return 1
            ;;
        *)
            printf "release: strict npm registry lookup for '%s@%s' returned HTTP %s\n" \
                "${package_name}" "${version}" "${status}" >&2
            return 2
            ;;
    esac
}

# Return 0 when a package version is already served, 1 after a successful
# publish, and 2 or 3 for a publish or registry-helper failure respectively.
release_npm_publish_one() {
    local package_name="${1:-}" version="${2:-}" tarball_path="${3:-}"
    local registry_url="${4:-https://registry.npmjs.org}" dist_tag="${5:-}" status=0
    local -a publish_args=(npm publish --access public --ignore-scripts)

    if [[ -n "${dist_tag}" ]]; then
        [[ "${dist_tag}" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || {
            printf "release: invalid npm dist-tag '%s'\n" "${dist_tag}" >&2
            return 2
        }
        publish_args+=(--tag "${dist_tag}")
    fi

    status=0
    release_npm_package_available "${package_name}" "${version}" "${registry_url}" || status="$?"
    case "${status}" in
        0)
            printf "npm package %s@%s is already served; skipping %s\n" \
                "${package_name}" "${version}" "${tarball_path##*/}"
            return 0
            ;;
        1)
            "${publish_args[@]}" "${tarball_path}" && return 1
            return 2
            ;;
        *)
            return 3
            ;;
    esac
}

release_npm_wait_for_platform_packages() {
    local version="${1:-}" registry_url="${2:-https://registry.npmjs.org}"
    local limit_seconds="${3:-1800}" poll_interval_seconds="${4:-10}"
    local started="${SECONDS}" elapsed=0 remaining=0 sleep_seconds=0 status=0 package_key package_name
    local -a pending=()

    release_validate_version "${version}" || return 1
    [[ "${limit_seconds}" =~ ^[1-9][0-9]*$ ]] || {
        printf "release: invalid npm registry wait limit '%s'\n" "${limit_seconds}" >&2
        return 1
    }
    [[ "${poll_interval_seconds}" =~ ^[0-9]+$ ]] || {
        printf "release: invalid npm registry poll interval '%s'\n" "${poll_interval_seconds}" >&2
        return 1
    }

    while :; do
        pending=()
        while IFS='|' read -r package_key _target _os _cpu _archive _binary; do
            package_name="@shukelabs/leg-${package_key}"
            status=0
            release_npm_package_available "${package_name}" "${version}" "${registry_url}" || status="$?"
            case "${status}" in
                0) ;;
                1) pending+=("${package_name}") ;;
                *) return "${status}" ;;
            esac
        done < <(release_npm_platform_rows)

        (( ${#pending[@]} == 0 )) && return 0
        elapsed=$(( SECONDS - started ))
        if (( elapsed >= limit_seconds )); then
            printf '::error::npm registry did not serve platform packages within %ss\n' \
                "${limit_seconds}" >&2
            printf 'missing npm platform packages: %s\n' "${pending[*]}" >&2
            return 1
        fi
        remaining=$(( limit_seconds - elapsed ))
        sleep_seconds="${poll_interval_seconds}"
        (( sleep_seconds > remaining )) && sleep_seconds="${remaining}"
        sleep "${sleep_seconds}"
    done
}

release_npm_publish_tarballs() {
    local version="${1:-}" tarball_dir="${2:-}"
    local registry_url="${3:-https://registry.npmjs.org}"
    local wait_limit_seconds="${4:-1800}" poll_interval_seconds="${5:-10}"
    local dist_tag="${6:-}"
    local package_key tarball package_name tarball_path status=0 index package_count
    local -a platform_packages=() platform_tarballs=() published=() skipped=()

    release_validate_version "${version}" || return 1
    [[ -d "${tarball_dir}" ]] || {
        printf "release: npm tarball directory not found '%s'\n" "${tarball_dir}" >&2
        return 1
    }
    tarball_dir="$(cd -- "${tarball_dir}" && pwd)" || return 1
    while IFS='|' read -r package_key _target _os _cpu _archive _binary; do
        platform_packages+=("@shukelabs/leg-${package_key}")
        platform_tarballs+=("shukelabs-leg-${package_key}-${version}.tgz")
    done < <(release_npm_platform_rows)

    for index in "${!platform_packages[@]}"; do
        package_name="${platform_packages[index]}"
        tarball="${platform_tarballs[index]}"
        tarball_path="${tarball_dir}/${tarball}"
        [[ -f "${tarball_path}" ]] || {
            printf "release: npm tarball not found '%s'\n" "${tarball_path}" >&2
            return 1
        }
        status=0
        release_npm_publish_one "${package_name}" "${version}" "${tarball_path}" \
            "${registry_url}" "${dist_tag}" || status="$?"
        case "${status}" in
            0)
                skipped+=("${tarball}")
                ;;
            1)
                published+=("${tarball}")
                ;;
            *)
                package_count=$(( ${#platform_tarballs[@]} + 1 ))
                echo "::error::npm publish failed after ${#published[@]} of ${package_count} packages"
                printf 'published before failure: %s\n' "${published[*]:-none}"
                printf 'skipped before failure: %s\n' "${skipped[*]:-none}"
                return 1
                ;;
        esac
    done

    release_npm_wait_for_platform_packages "${version}" "${registry_url}" \
        "${wait_limit_seconds}" "${poll_interval_seconds}" || return "$?"

    package_name='@shukelabs/leg'
    tarball="shukelabs-leg-${version}.tgz"
    tarball_path="${tarball_dir}/${tarball}"
    [[ -f "${tarball_path}" ]] || {
        printf "release: npm tarball not found '%s'\n" "${tarball_path}" >&2
        return 1
    }
    package_count=$(( ${#platform_tarballs[@]} + 1 ))
    status=0
    release_npm_publish_one "${package_name}" "${version}" "${tarball_path}" \
        "${registry_url}" "${dist_tag}" || status="$?"
    case "${status}" in
        0)
            ;;
        1)
            published+=("${tarball}")
            ;;
        *)
            echo "::error::npm publish failed after ${#published[@]} of ${package_count} packages"
            printf 'published before failure: %s\n' "${published[*]:-none}"
            printf 'skipped before failure: %s\n' "${skipped[*]:-none}"
            return 1
            ;;
    esac
}

release_github_published_release_tags_desc() {
    local repository="${1:-}" tag=""

    [[ -n "${repository}" ]] || {
        printf 'release: GitHub release listing requires a repository\n' >&2
        return 2
    }
    gh api --paginate "repos/${repository}/releases?per_page=100" \
        --jq '.[] | select(.draft == false) | .tag_name' |
        while IFS= read -r tag; do
            release_is_valid_tag "${tag}" || continue
            printf '%s\n' "${tag}"
        done | sort -V -r
}

release_github_latest_release_tag() {
    local repository="${1:-}" response_path="" error_path="" tag=""
    local gh_status=0 http_status=""

    [[ -n "${repository}" ]] || {
        printf 'release: GitHub latest release lookup requires a repository\n' >&2
        return 2
    }
    response_path="$(mktemp)" || return 2
    error_path="$(mktemp)" || {
        rm -f -- "${response_path}"
        return 2
    }
    gh api --include "repos/${repository}/releases/latest" \
        >"${response_path}" 2>"${error_path}" || gh_status="$?"
    http_status="$(awk '$1 ~ /^HTTP\// { print $2; exit }' "${response_path}")"

    case "${http_status}" in
        200)
            tag="$(awk 'BEGIN { body = 0 } body { print; next } /^\r?$/ { body = 1 }' "${response_path}" \
                | node -e 'const fs = require("node:fs"); const body = fs.readFileSync(0, "utf8"); try { const tag = JSON.parse(body).tag_name; if (tag) process.stdout.write(tag); } catch (_) {}')" || {
                    rm -f -- "${response_path}" "${error_path}"
                    return 2
                }
            rm -f -- "${response_path}" "${error_path}"
            release_validate_tag "${tag}" || return 2
            printf '%s\n' "${tag}"
            return 0
            ;;
        404)
            rm -f -- "${response_path}" "${error_path}"
            return 1
            ;;
    esac

    cat "${error_path}" >&2
    rm -f -- "${response_path}" "${error_path}"
    if [[ -n "${http_status}" ]]; then
        printf "release: GitHub latest release lookup returned HTTP %s\n" \
            "${http_status}" >&2
    elif (( gh_status != 0 )); then
        printf 'release: GitHub latest release lookup failed\n' >&2
    else
        printf 'release: GitHub latest release lookup returned no HTTP status\n' >&2
    fi
    return 2
}

release_npm_latest_version() {
    local registry_url="${1:-https://registry.npmjs.org}" version=""

    version="$(npm view @shukelabs/leg dist-tags.latest --registry "${registry_url}" --silent 2>/dev/null)" || {
        printf 'release: cannot read the npm latest dist-tag\n' >&2
        return 2
    }
    version="$(tr -d '[:space:]' <<< "${version}")"
    release_validate_version "${version}" || return 2
    printf '%s\n' "${version}"
}

release_validate_npm_dist_tag_version() {
    local npm_version="${1:-}" major="" minor="" patch=""

    [[ "${npm_version}" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || {
        printf "release: npm %s is too old for trusted dist-tag promotion; use npm >= 11.21.0 or >= 12.2.0\n" \
            "${npm_version}" >&2
        return 1
    }
    major="${BASH_REMATCH[1]}"
    minor="${BASH_REMATCH[2]}"
    patch="${BASH_REMATCH[3]}"
    if (( major > 12 || (major == 12 && minor >= 2) || (major == 11 && minor >= 21) )); then
        return 0
    fi
    printf "release: npm %s is too old for trusted dist-tag promotion; use npm >= 11.21.0 or >= 12.2.0\n" \
        "${npm_version}" >&2
    return 1
}

release_npm_package_set_available_strict() {
    local version="${1:-}" registry_url="${2:-https://registry.npmjs.org}"
    local package_name="" package_key="" status=0

    release_validate_version "${version}" || return 2
    while read -r package_name; do
        status=0
        release_npm_package_available_strict "${package_name}" "${version}" "${registry_url}" || status="$?"
        case "${status}" in
            0) ;;
            1) return 1 ;;
            *) return 2 ;;
        esac
    done < <(
        printf '@shukelabs/leg\n'
        while IFS='|' read -r package_key _target _os _cpu _archive _binary; do
            printf '@shukelabs/leg-%s\n' "${package_key}"
        done < <(release_npm_platform_rows)
    )
}

release_select_promotion_version() {
    local repository="${1:-}" requested_version="${2:-}" registry_url="${3:-https://registry.npmjs.org}"
    local version="" current_tag="" tag="" tags="" status=0 latest_status=0 selected_complete=0

    if [[ -n "${requested_version}" ]]; then
        version="${requested_version#v}"
        release_validate_version "${version}" || return 1
        tags="$(release_github_published_release_tags_desc "${repository}")" || return 2
        if ! grep -Fxq "v${version}" <<< "${tags}"; then
            printf "release: published GitHub Release 'v%s' was not found\n" "${version}" >&2
            return 1
        fi
    else
        current_tag=""
        current_tag="$(release_github_latest_release_tag "${repository}")" || latest_status="$?"
        case "${latest_status}" in
            0)
                ;;
            1)
                ;;
            *)
                return 2
                ;;
        esac

        tags="$(release_github_published_release_tags_desc "${repository}")" || return 2
        if [[ -n "${current_tag}" ]] && ! grep -Fxq "${current_tag}" <<< "${tags}"; then
            printf "release: GitHub Latest '%s' is missing from the release list\n" \
                "${current_tag}" >&2
            return 2
        fi
        while IFS= read -r tag; do
            [[ -n "${tag}" ]] || continue
            if [[ -n "${current_tag}" && "${tag}" == "${current_tag}" ]]; then
                version="${tag#v}"
                break
            fi
            status=0
            release_npm_package_set_available_strict "${tag#v}" "${registry_url}" || status="$?"
            case "${status}" in
                0)
                    version="${tag#v}"
                    selected_complete=1
                    break
                    ;;
                1)
                    ;;
                *)
                    printf "release: cannot determine whether release '%s' is complete\n" "${tag}" >&2
                    return 2
                    ;;
            esac
        done <<< "${tags}"
        [[ -n "${version}" ]] || {
            printf 'release: no complete release is available for promotion\n' >&2
            return 1
        }
    fi

    if (( selected_complete == 0 )); then
        status=0
        release_npm_package_set_available_strict "${version}" "${registry_url}" || status="$?"
        case "${status}" in
            0) ;;
            1)
                printf "release: GitHub Release 'v%s' is not complete on npm\n" "${version}" >&2
                return 1
                ;;
            *)
                printf "release: cannot determine whether release 'v%s' is complete\n" "${version}" >&2
                return 2
                ;;
        esac
    fi
    printf '%s\n' "${version}"
}

release_promote_release() {
    local repository="${1:-}" requested_version="${2:-}" registry_url="${3:-https://registry.npmjs.org}"
    local version="" tag="" npm_latest="" github_latest="" status=0

    version="$(release_select_promotion_version "${repository}" "${requested_version}" "${registry_url}")" || return "$?"
    tag="v${version}"
    npm_latest="$(release_npm_latest_version "${registry_url}")" || return 2
    github_latest=""
    github_latest="$(release_github_latest_release_tag "${repository}")" || status="$?"
    case "${status}" in
        0)
            ;;
        1)
            ;;
        *)
            return 2
            ;;
    esac

    if [[ "${npm_latest}" == "${version}" ]]; then
        printf "npm latest is already %s; skipping dist-tag update\n" "${version}"
    else
        npm dist-tag add "@shukelabs/leg@${version}" latest --registry "${registry_url}" || return 2
    fi
    if [[ "${github_latest}" == "${tag}" ]]; then
        printf "GitHub Latest is already %s; skipping release update\n" "${tag}"
    else
        gh release edit "${tag}" --repo "${repository}" --prerelease=false --latest || return 2
    fi
}

release_npm_binary_names() {
    local suffix="${1:-}"
    printf '%s\n' "leg${suffix}" "leg-tui${suffix}" "leg-web${suffix}" "leg-ui-supervisor${suffix}"
}

release_third_party_notices_path() {
    printf '%s/THIRD_PARTY_NOTICES.txt\n' "$(release_repo_root)"
}

# Render THIRD_PARTY_NOTICES.txt from one `cargo metadata` JSON document per
# release target plus the vendored material under THIRD_PARTY_LICENSES/. The
# crate set is the union of non-dev (normal and build) dependencies reachable
# from each shipped binary's package; first-party packages are excluded.
# cargo metadata's resolve can be a superset of what is compiled (it keeps
# optional deps named only by weak `dep?/feature` entries); over-listing a
# crate is harmless, missing one is not.
# Output is deterministic: sorted, LF-only, and free of local paths. Missing or
# unsupported license metadata fails instead of producing a partial bundle.
release_third_party_notices_render() {
    local third_party_dir="${1:-}"
    local bundle_title="leg" binary_scope="the leg release binaries"
    local generated_by='scripts/release.sh third-party-notices'
    shift || true

    if [[ "${1:-}" == '--bundle' ]]; then
        bundle_title="${2:-}"
        binary_scope="${3:-}"
        generated_by="${4:-}"
        [[ -n "${bundle_title}" && -n "${binary_scope}" && -n "${generated_by}" ]] || {
            printf 'release: incomplete third-party notice bundle metadata\n' >&2
            return 1
        }
        shift 4
    fi

    [[ -d "${third_party_dir}" && "$#" -gt 0 ]] || {
        printf 'release: third-party notice inputs are incomplete\n' >&2
        return 1
    }
    command -v node >/dev/null 2>&1 || {
        printf 'release: node is required to render third-party notices\n' >&2
        return 1
    }

    node - "${third_party_dir}" "${bundle_title}" "${binary_scope}" "${generated_by}" "$@" <<'NODE'
const fs = require('node:fs');
const path = require('node:path');

const [, , thirdPartyDir, bundleTitle, binaryScope, generatedBy, ...metadataPaths] = process.argv;
const SUPPORTED_LICENSES = new Set([
  '0BSD', 'Apache-2.0', 'BSD-3-Clause', 'BSL-1.0', 'CC0-1.0', 'CDLA-Permissive-2.0', 'ISC',
  'MIT', 'MIT-0', 'MIT/Apache-2.0', 'Unicode-3.0', 'Unlicense', 'Zlib',
]);
const SUPPORTED_LICENSE_EXCEPTIONS = new Map([
  ['Apache-2.0', new Set(['LLVM-exception'])],
]);
const LICENSE_FILE = /^(licen[cs]e|copying|notice|unlicense|copyright)/i;
const RULE = '='.repeat(79);

function fail(message) {
  console.error(`release: third-party notices: ${message}`);
  process.exit(1);
}

function readText(filePath) {
  const text = fs.readFileSync(filePath, 'utf8').replace(/\r\n?/g, '\n');
  return text.endsWith('\n') ? text : `${text}\n`;
}

function byCodePoint(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

// Validates the SPDX expression grammar used by Cargo (`OR` binds looser than
// `AND`, parentheses group) and permits the legacy `MIT/Apache-2.0` metadata
// used by some crates, while requiring every term to be allowlisted.
function checkLicense(pkg) {
  const label = `${pkg.name} ${pkg.version}`;
  if (typeof pkg.license !== 'string' || pkg.license.trim() === '') {
    fail(`${label} has no SPDX license expression`);
  }
  const expression = pkg.license
    .replace(/MIT\s*\/\s*Apache-2\.0/g, 'MIT/Apache-2.0')
    .replace(/Apache-2\.0\s*\/\s*MIT/g, 'MIT/Apache-2.0');
  const tokens = expression.match(/[()]|[^\s()]+/g);
  let index = 0;
  const malformed = () => fail(`${label} has malformed license expression '${pkg.license}'`);
  function atom() {
    const token = tokens[index++];
    if (token === '(') {
      disjunction();
      if (tokens[index++] !== ')') malformed();
    } else if (token === undefined || token === ')' || token === 'AND' || token === 'OR') {
      malformed();
    } else if (!SUPPORTED_LICENSES.has(token)) {
      fail(`${label} uses unsupported license term '${token}' in '${pkg.license}'`);
    }
    if (tokens[index] === 'WITH') {
      index++;
      const exception = tokens[index++];
      if (!SUPPORTED_LICENSE_EXCEPTIONS.get(token)?.has(exception)) {
        fail(`${label} uses unsupported license exception '${exception}' in '${pkg.license}'`);
      }
    }
  }
  function conjunction() {
    atom();
    while (tokens[index] === 'AND') { index++; atom(); }
  }
  function disjunction() {
    conjunction();
    while (tokens[index] === 'OR') { index++; conjunction(); }
  }
  disjunction();
  if (index !== tokens.length) malformed();
}

const crates = new Map();
for (const metadataPath of metadataPaths) {
  let metadata;
  try {
    metadata = JSON.parse(fs.readFileSync(metadataPath, 'utf8'));
  } catch (error) {
    fail(`invalid cargo metadata ${metadataPath}: ${error.message}`);
  }
  const root = metadata.resolve?.root;
  if (!root) fail(`${metadataPath} has no resolved root package`);
  const packages = new Map(metadata.packages.map((pkg) => [pkg.id, pkg]));
  const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
  const pending = [root];
  const seen = new Set();
  while (pending.length > 0) {
    const id = pending.pop();
    if (seen.has(id)) continue;
    seen.add(id);
    const node = nodes.get(id);
    if (!node) fail(`${metadataPath} has no resolve node for ${id}`);
    for (const dep of node.deps) {
      if (dep.dep_kinds.some((kind) => kind.kind !== 'dev')) pending.push(dep.pkg);
    }
  }
  seen.delete(root);
  for (const id of seen) {
    const pkg = packages.get(id);
    if (!pkg) fail(`${metadataPath} has no package entry for ${id}`);
    if (pkg.source === null && (pkg.name === 'leg' || pkg.name.startsWith('leg-'))) {
      continue; // The leg workspace's own crates are first-party.
    }
    crates.set(id, pkg);
  }
}

const sections = [];
const ordered = [...crates.values()].sort((a, b) =>
  byCodePoint(a.name, b.name) || byCodePoint(a.version, b.version) || byCodePoint(a.id, b.id));
for (const pkg of ordered) {
  checkLicense(pkg);
  const crateDir = path.dirname(pkg.manifest_path);
  const licenseFiles = fs.readdirSync(crateDir)
    .filter((name) => LICENSE_FILE.test(name) && fs.statSync(path.join(crateDir, name)).isFile())
    .sort(byCodePoint);
  if (licenseFiles.length === 0) fail(`${pkg.name} ${pkg.version} ships no license file`);
  const source = pkg.source ?? (pkg.name === 'crossterm'
    ? `path (vendored crates.io crossterm ${pkg.version}, patched)`
    : 'path');
  let section = `${RULE}\nCrate: ${pkg.name} ${pkg.version}\nLicense: ${pkg.license}\n` +
    `Source: ${source}\n`;
  for (const name of licenseFiles) {
    section += `\n--- ${pkg.name} ${pkg.version}: ${name} ---\n${readText(path.join(crateDir, name))}`;
  }
  sections.push(section);
}

function walk(dir, prefix) {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) return walk(path.join(dir, entry.name), relative);
    if (entry.isFile()) return [relative];
    fail(`unsupported entry THIRD_PARTY_LICENSES/${relative}`);
  });
}
const bundled = walk(thirdPartyDir, '').sort(byCodePoint);
if (bundled.length === 0) fail('THIRD_PARTY_LICENSES/ is empty');
for (const relative of bundled) {
  sections.push(`${RULE}\nBundled material: THIRD_PARTY_LICENSES/${relative}\n\n` +
    readText(path.join(thirdPartyDir, ...relative.split('/'))));
}

process.stdout.write(
  `THIRD-PARTY NOTICES FOR ${bundleTitle}\n\n` +
  `Generated by \`${generatedBy}\`; do not edit by hand.\n` +
  `Lists every third-party Rust crate built into ${binaryScope} with\n` +
  'its license expression and shipped license texts, followed by the bundled\n' +
  'third-party material from THIRD_PARTY_LICENSES/.\n\n' +
  sections.join('\n'));
NODE
}

release_third_party_notices_generate() {
    local repo_root="${1:-$(release_repo_root)}"
    local metadata_dir="" package_key target _os _cpu _archive _binary manifest index status=0
    local -a metadata_paths=()
    local -a manifests=(
        "${repo_root}/Cargo.toml"
        "${repo_root}/companions/leg-ui-client/Cargo.toml"
        "${repo_root}/companions/leg-tui/Cargo.toml"
        "${repo_root}/companions/leg-web/Cargo.toml"
    )

    metadata_dir="$(mktemp -d)" || return 1
    while IFS='|' read -r package_key target _os _cpu _archive _binary; do
        for index in "${!manifests[@]}"; do
            manifest="${manifests[index]}"
            cargo metadata --locked --format-version 1 --filter-platform "${target}" \
                --manifest-path "${manifest}" \
                >"${metadata_dir}/${package_key}-${index}.json" || status="$?"
            (( status == 0 )) || break
            metadata_paths+=("${metadata_dir}/${package_key}-${index}.json")
        done
        (( status == 0 )) || break
    done < <(release_npm_platform_rows)
    if (( status == 0 )); then
        release_third_party_notices_render "${repo_root}/THIRD_PARTY_LICENSES" \
            "${metadata_paths[@]}" || status="$?"
    else
        printf 'release: cargo metadata failed\n' >&2
    fi
    rm -rf -- "${metadata_dir}"
    return "${status}"
}

release_third_party_notices_check() {
    local repo_root="${1:-$(release_repo_root)}"
    local notice_path="${2:-${repo_root}/THIRD_PARTY_NOTICES.txt}" generated="" status=0

    [[ -f "${notice_path}" ]] || {
        printf "release: third-party notices not found '%s'\n" "${notice_path}" >&2
        return 1
    }
    generated="$(mktemp)" || return 1
    release_third_party_notices_generate "${repo_root}" >"${generated}" || status="$?"
    if (( status == 0 )) && ! cmp -s "${generated}" "${notice_path}"; then
        printf "release: '%s' is stale; run: bash scripts/release.sh third-party-notices > THIRD_PARTY_NOTICES.txt\n" \
            "${notice_path}" >&2
        status=1
    fi
    rm -f -- "${generated}"
    return "${status}"
}

# Renders the notices of one binary bundle: the crates of each manifest under
# the repository root, resolved for one target.
release_bundle_notices_generate() {
    local repo_root="${1:-}" target="${2:-}" title="${3:-}" scope="${4:-}" generated_by="${5:-}"
    local metadata_dir="" manifest="" index=0 status=0
    local -a metadata_paths=()
    shift 5

    metadata_dir="$(mktemp -d)" || return 1
    for manifest in "$@"; do
        cargo metadata --locked --format-version 1 --filter-platform "${target}" \
            --manifest-path "${repo_root}/${manifest}" >"${metadata_dir}/${index}.json" || status="$?"
        (( status == 0 )) || break
        metadata_paths+=("${metadata_dir}/${index}.json")
        index=$((index + 1))
    done
    if (( status == 0 )); then
        release_third_party_notices_render "${repo_root}/THIRD_PARTY_LICENSES" \
            --bundle "${title}" "${scope}" "${generated_by}" \
            "${metadata_paths[@]}" || status="$?"
    fi
    rm -rf -- "${metadata_dir}"
    return "${status}"
}

release_web_trial_notices_generate() {
    local repo_root target="${1:-}"
    repo_root="$(release_repo_root)" || return 1

    [[ -n "${target}" ]] || {
        printf 'release: Web trial notices require a Rust target triple\n' >&2
        return 1
    }
    release_bundle_notices_generate "${repo_root}" "${target}" \
        'leg Web trial bundle' \
        'the leg, leg-web, and leg-ui-supervisor binaries in the leg Web trial bundle' \
        "scripts/release.sh web-trial-notices ${target}" \
        Cargo.toml companions/leg-ui-client/Cargo.toml companions/leg-web/Cargo.toml
}

release_tui_trial_notices_generate() {
    local repo_root target="${1:-}"
    repo_root="$(release_repo_root)" || return 1

    [[ -n "${target}" ]] || {
        printf 'release: TUI trial notices require a Rust target triple\n' >&2
        return 1
    }
    release_bundle_notices_generate "${repo_root}" "${target}" \
        'leg TUI trial bundle' \
        'the leg, leg-tui, and leg-ui-supervisor binaries in the leg TUI trial bundle' \
        "scripts/release.sh tui-trial-notices ${target}" \
        Cargo.toml companions/leg-ui-client/Cargo.toml companions/leg-tui/Cargo.toml
}

# The notices of the guest programs in the iOS app. The app pins a released
# bundle, so the source root is an export of that release tag.
release_ish_mobile_notices_generate() {
    local target="${1:-}" repo_root="${2:-}"

    [[ -n "${target}" ]] || {
        printf 'release: iOS guest notices require a Rust target triple\n' >&2
        return 1
    }
    [[ -n "${repo_root}" ]] || repo_root="$(release_repo_root)" || return 1
    release_bundle_notices_generate "${repo_root}" "${target}" \
        'leg iOS guest bundle' \
        'the leg, leg-tui, leg-web, leg-ui-supervisor, and leg-bridge binaries in the leg iOS guest bundle' \
        "scripts/release.sh ish-mobile-notices ${target}" \
        Cargo.toml companions/leg-ui-client/Cargo.toml companions/leg-tui/Cargo.toml companions/leg-web/Cargo.toml
}

release_npm_write_root_manifest() {
    local version="${1:-}"

    release_validate_version "${version}" || return 1
    cat <<EOF
{
  "name": "@shukelabs/leg",
  "version": "${version}",
  "description": "Agent-friendly headless agent (ask/session) CLI.",
  "license": "UNLICENSED",
  "repository": {
    "type": "git",
    "url": "git+https://github.com/SHUKE-LABS/leg.git"
  },
  "bin": {
    "leg": "bin/leg.js",
    "leg-tui": "bin/leg-tui.js",
    "leg-web": "bin/leg-web.js"
  },
  "files": [
    "bin",
    "THIRD_PARTY_NOTICES.txt"
  ],
  "os": [
    "darwin",
    "linux",
    "win32"
  ],
  "cpu": [
    "x64",
    "arm64",
    "arm"
  ],
  "publishConfig": {
    "access": "public"
  },
  "optionalDependencies": {
    "@shukelabs/leg-linux-x64": "${version}",
    "@shukelabs/leg-linux-arm64": "${version}",
    "@shukelabs/leg-linux-arm": "${version}",
    "@shukelabs/leg-darwin-x64": "${version}",
    "@shukelabs/leg-darwin-arm64": "${version}",
    "@shukelabs/leg-win32-x64": "${version}"
  }
}
EOF
}

release_npm_write_platform_manifest() {
    local version="${1:-}" package_key="${2:-}" npm_os="${3:-}" npm_cpu="${4:-}"

    release_validate_version "${version}" || return 1
    [[ -n "${package_key}" && -n "${npm_os}" && -n "${npm_cpu}" ]] || {
        printf 'release: incomplete npm platform metadata\n' >&2
        return 1
    }
    cat <<EOF
{
  "name": "@shukelabs/leg-${package_key}",
  "version": "${version}",
  "description": "Native leg and UI companion binaries for ${npm_os}/${npm_cpu}.",
  "license": "UNLICENSED",
  "repository": {
    "type": "git",
    "url": "git+https://github.com/SHUKE-LABS/leg.git"
  },
  "files": [
    "bin",
    "THIRD_PARTY_NOTICES.txt"
  ],
  "os": [
    "${npm_os}"
  ],
  "cpu": [
    "${npm_cpu}"
  ],
  "publishConfig": {
    "access": "public"
  }
}
EOF
}

release_npm_validate_manifest() {
    local manifest_path="${1:-}" expected_name="${2:-}" version="${3:-}"
    local kind="${4:-}" npm_os="${5:-}" npm_cpu="${6:-}"

    [[ -f "${manifest_path}" ]] || {
        printf "release: npm manifest not found '%s'\n" "${manifest_path}" >&2
        return 1
    }
    command -v node >/dev/null 2>&1 || {
        printf 'release: node is required to validate npm manifests\n' >&2
        return 1
    }

    node - "${manifest_path}" "${expected_name}" "${version}" "${kind}" \
        "${npm_os}" "${npm_cpu}" <<'NODE'
const fs = require('node:fs');

const [, , manifestPath, expectedName, expectedVersion, kind, expectedOs, expectedCpu] = process.argv;
let manifest;
try {
  manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
} catch (error) {
  console.error(`release: invalid npm manifest ${manifestPath}: ${error.message}`);
  process.exit(1);
}

function fail(message) {
  console.error(`release: ${manifestPath}: ${message}`);
  process.exit(1);
}

if (manifest.name !== expectedName) fail(`name '${manifest.name}' does not match '${expectedName}'`);
if (manifest.version !== expectedVersion) fail(`version '${manifest.version}' does not match '${expectedVersion}'`);
if (manifest.license !== 'UNLICENSED') fail("license must be UNLICENSED");
if (manifest.scripts) fail('scripts are not allowed in registry packages');
if (JSON.stringify(manifest.files) !== JSON.stringify(['bin', 'THIRD_PARTY_NOTICES.txt'])) {
  fail('files must contain only bin and THIRD_PARTY_NOTICES.txt');
}
if (manifest.publishConfig?.access !== 'public') fail('publishConfig.access must be public');
function sameObject(actual, expected) {
  if (!actual || typeof actual !== 'object' || Array.isArray(actual)) return false;
  const actualKeys = Object.keys(actual).sort();
  const expectedKeys = Object.keys(expected).sort();
  return actualKeys.length === expectedKeys.length &&
    actualKeys.every((key, index) => key === expectedKeys[index] && actual[key] === expected[key]);
}

if (!sameObject(manifest.repository, {
  type: 'git',
  url: 'git+https://github.com/SHUKE-LABS/leg.git',
})) fail("repository must be { type: 'git', url: 'git+https://github.com/SHUKE-LABS/leg.git' }");

if (kind === 'root') {
  if (!sameObject(manifest.bin, {
    leg: 'bin/leg.js', 'leg-tui': 'bin/leg-tui.js', 'leg-web': 'bin/leg-web.js',
  })) fail('bin must expose exactly leg, leg-tui, and leg-web shims');
  if (JSON.stringify(manifest.os) !== JSON.stringify(['darwin', 'linux', 'win32'])) {
    fail('os matrix is incorrect');
  }
  if (JSON.stringify(manifest.cpu) !== JSON.stringify(['x64', 'arm64', 'arm'])) {
    fail('cpu matrix is incorrect');
  }
  const expectedDependencies = {
    '@shukelabs/leg-linux-x64': expectedVersion,
    '@shukelabs/leg-linux-arm64': expectedVersion,
    '@shukelabs/leg-linux-arm': expectedVersion,
    '@shukelabs/leg-darwin-x64': expectedVersion,
    '@shukelabs/leg-darwin-arm64': expectedVersion,
    '@shukelabs/leg-win32-x64': expectedVersion,
  };
  if (!sameObject(manifest.optionalDependencies, expectedDependencies)) {
    fail('optionalDependencies must list all six platform packages at the release version');
  }
} else if (kind === 'platform') {
  if (manifest.bin) fail('platform packages must not expose commands');
  if (JSON.stringify(manifest.os) !== JSON.stringify([expectedOs])) fail(`os must be ${expectedOs}`);
  if (JSON.stringify(manifest.cpu) !== JSON.stringify([expectedCpu])) fail(`cpu must be ${expectedCpu}`);
} else {
  fail(`unknown manifest kind '${kind}'`);
}
NODE
}

release_npm_validate_notice() {
    local package_dir="${1:-}"

    cmp -s "${package_dir}/THIRD_PARTY_NOTICES.txt" "$(release_third_party_notices_path)" || {
        printf "release: '%s' lacks the generated THIRD_PARTY_NOTICES.txt\n" "${package_dir}" >&2
        return 1
    }
}

release_npm_validate_package_set() {
    local version="${1:-}" package_root="${2:-}"
    local package_key target npm_os npm_cpu archive binary package_dir
    local entry entry_name file_count command binary_name suffix

    release_validate_version "${version}" || return 1
    [[ -d "${package_root}" ]] || {
        printf "release: npm package directory not found '%s'\n" "${package_root}" >&2
        return 1
    }

    package_dir="${package_root}/leg"
    release_npm_validate_manifest "${package_dir}/package.json" \
        '@shukelabs/leg' "${version}" root || return 1
    while read -r command; do
        cmp -s "${package_dir}/bin/${command}.js" "$(release_npm_shim_path "${command}")" || {
            printf "release: staged npm shim differs from packaging/npm/%s.js\n" "${command}" >&2
            return 1
        }
    done < <(release_npm_commands)
    release_npm_validate_notice "${package_dir}" || return 1
    file_count="$(find "${package_dir}" -type f | wc -l | tr -d ' ')"
    [[ "${file_count}" == 5 ]] || {
        printf "release: root npm package must contain exactly package.json, three shims, and THIRD_PARTY_NOTICES.txt\n" >&2
        return 1
    }

    while IFS='|' read -r package_key target npm_os npm_cpu archive binary; do
        package_dir="${package_root}/leg-${package_key}"
        release_npm_validate_manifest "${package_dir}/package.json" \
            "@shukelabs/leg-${package_key}" "${version}" platform \
            "${npm_os}" "${npm_cpu}" || return 1
        suffix="${binary#leg}"
        while read -r binary_name; do
            [[ -f "${package_dir}/bin/${binary_name}" ]] || {
                printf "release: native binary '%s' missing from '%s'\n" "${binary_name}" "${package_dir}" >&2
                return 1
            }
        done < <(release_npm_binary_names "${suffix}")
        release_npm_validate_notice "${package_dir}" || return 1
        file_count="$(find "${package_dir}" -type f | wc -l | tr -d ' ')"
        [[ "${file_count}" == 6 ]] || {
            printf "release: npm package '%s' contains unexpected files\n" "${package_dir}" >&2
            return 1
        }
    done < <(release_npm_platform_rows)

    for entry in "${package_root}"/*; do
        [[ -d "${entry}" ]] || {
            printf "release: unexpected file in npm package staging '%s'\n" "${entry}" >&2
            return 1
        }
        entry_name="${entry##*/}"
        case "${entry_name}" in
            leg|leg-linux-x64|leg-linux-arm64|leg-linux-arm|leg-darwin-x64|leg-darwin-arm64|leg-win32-x64) ;;
            *)
                printf "release: unexpected npm package directory '%s'\n" "${entry_name}" >&2
                return 1
                ;;
        esac
    done
}

release_npm_stage_packages() {
    local version="${1:-}" archive_dir="${2:-}" output_dir="${3:-}"
    local staging="" package_key target npm_os npm_cpu archive binary
    local archive_path package_dir extract_dir extracted_binary command binary_name suffix

    release_validate_version "${version}" || return 1
    [[ -d "${archive_dir}" ]] || {
        printf "release: archive directory not found '%s'\n" "${archive_dir}" >&2
        return 1
    }
    [[ -n "${output_dir}" && ! -e "${output_dir}" ]] || {
        printf "release: npm staging output must be a new path '%s'\n" "${output_dir}" >&2
        return 1
    }
    while read -r command; do
        [[ -f "$(release_npm_shim_path "${command}")" ]] || {
            printf 'release: npm shim source is missing for %s\n' "${command}" >&2
            return 1
        }
    done < <(release_npm_commands)
    [[ -f "$(release_third_party_notices_path)" ]] || {
        printf 'release: THIRD_PARTY_NOTICES.txt is missing\n' >&2
        return 1
    }

    mkdir -p -- "$(dirname -- "${output_dir}")"
    staging="$(mktemp -d "${output_dir}.XXXXXX")" || return 1
    mkdir -p "${staging}/leg/bin"
    while read -r command; do
        cp -- "$(release_npm_shim_path "${command}")" "${staging}/leg/bin/${command}.js"
        chmod +x "${staging}/leg/bin/${command}.js"
    done < <(release_npm_commands)
    release_npm_write_root_manifest "${version}" >"${staging}/leg/package.json"
    cp -- "$(release_third_party_notices_path)" "${staging}/leg/THIRD_PARTY_NOTICES.txt"

    while IFS='|' read -r package_key target npm_os npm_cpu archive binary; do
        archive_path="${archive_dir}/leg-${version}-${target}.${archive}"
        package_dir="${staging}/leg-${package_key}"
        extract_dir="${staging}/.extract-${package_key}"
        [[ -f "${archive_path}" ]] || {
            printf "release: target archive not found '%s'\n" "${archive_path}" >&2
            rm -rf -- "${staging}"
            return 1
        }
        mkdir -p "${package_dir}/bin" "${extract_dir}"
        case "${archive}" in
            tar.gz)
                tar -xzf "${archive_path}" -C "${extract_dir}"
                ;;
            zip)
                unzip -q "${archive_path}" -d "${extract_dir}"
                ;;
            *)
                printf "release: unsupported npm archive type '%s'\n" "${archive}" >&2
                rm -rf -- "${staging}"
                return 1
                ;;
        esac
        suffix="${binary#leg}"
        while read -r binary_name; do
            extracted_binary="${extract_dir}/${binary_name}"
            [[ -f "${extracted_binary}" ]] || {
                printf "release: expected binary '%s' missing from '%s'\n" "${binary_name}" "${archive_path}" >&2
                rm -rf -- "${staging}"
                return 1
            }
            cp -- "${extracted_binary}" "${package_dir}/bin/${binary_name}"
            [[ "${npm_os}" == 'win32' ]] || chmod +x "${package_dir}/bin/${binary_name}"
        done < <(release_npm_binary_names "${suffix}")
        release_npm_write_platform_manifest "${version}" "${package_key}" \
            "${npm_os}" "${npm_cpu}" >"${package_dir}/package.json"
        cp -- "$(release_third_party_notices_path)" "${package_dir}/THIRD_PARTY_NOTICES.txt"
        rm -rf -- "${extract_dir}"
    done < <(release_npm_platform_rows)

    if ! release_npm_validate_package_set "${version}" "${staging}"; then
        rm -rf -- "${staging}"
        return 1
    fi
    mv -- "${staging}" "${output_dir}"
}

# Check the packed artifacts themselves, not only the staging tree: every npm
# tarball must carry the generated notice and never the proprietary LICENSE.
release_npm_verify_tarballs() {
    local tarball_dir="${1:-}" notice_path="" tarball="" entries="" expected_count=0
    local -a tarballs=()

    [[ -d "${tarball_dir}" ]] || {
        printf "release: npm tarball directory not found '%s'\n" "${tarball_dir}" >&2
        return 1
    }
    notice_path="$(release_third_party_notices_path)"
    expected_count="$(release_npm_package_directories | wc -l | tr -d ' ')"
    tarballs=("${tarball_dir}"/*.tgz)
    [[ -f "${tarballs[0]}" && "${#tarballs[@]}" == "${expected_count}" ]] || {
        printf "release: expected %s npm tarballs in '%s'\n" "${expected_count}" "${tarball_dir}" >&2
        return 1
    }
    for tarball in "${tarballs[@]}"; do
        entries="$(tar -tzf "${tarball}")" || return 1
        if ! grep -qx 'package/THIRD_PARTY_NOTICES.txt' <<<"${entries}" ||
            ! tar -xzOf "${tarball}" package/THIRD_PARTY_NOTICES.txt | cmp -s - "${notice_path}"; then
            printf "release: '%s' lacks the generated THIRD_PARTY_NOTICES.txt\n" "${tarball}" >&2
            return 1
        fi
        if grep -Eiq '^package/licen[cs]e' <<<"${entries}"; then
            printf "release: '%s' must not contain a LICENSE file\n" "${tarball}" >&2
            return 1
        fi
    done
}

release_sha256_sum() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$@"
    else
        printf 'release: sha256sum or shasum is required\n' >&2
        return 1
    fi
}

release_sha256_check() {
    local checksum_path="${1:-}"

    [[ -f "${checksum_path}" ]] || {
        printf "release: checksum file not found '%s'\n" "${checksum_path}" >&2
        return 1
    }
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum --check "${checksum_path}"
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 --check "${checksum_path}"
    else
        printf 'release: sha256sum or shasum is required\n' >&2
        return 1
    fi
}

# iSH hosts an Alpine Linux userland on iOS, so the bundle below ships ELF32
# i386 executables built for i686-unknown-linux-musl. This is a Linux artifact
# for an emulated guest: it is not a native iOS binary, and it has no access
# to iOS host APIs such as Photos, Files, or Shortcuts.
release_ish_target() {
    printf 'i686-unknown-linux-musl\n'
}

release_ish_alpine_release() {
    printf '3.20.3\n'
}

release_ish_alpine_image() {
    printf 'alpine:%s\n' "$(release_ish_alpine_release)"
}

release_ish_docker_platform() {
    printf 'linux/386\n'
}

release_ish_manifest_name() {
    printf 'ish-compatibility-v1.json\n'
}

# Two bundles share this machinery. The generic bundle is the interactive iSH
# install. The iOS LegHost imports the "ios-mobile" bundle instead: the same
# programs plus leg-bridge. Only the mobile manifest carries `bundle_kind`, so
# the two cannot stand in for each other.
release_ish_mobile_bundle_kind() {
    printf 'ios-mobile\n'
}

release_ish_validate_kind() {
    case "${1:-}" in
        generic | ios-mobile) return 0 ;;
    esac
    printf "release: unknown iSH bundle kind '%s'\n" "${1:-}" >&2
    return 1
}

release_ish_binary_names() {
    case "${1:-generic}" in
        ios-mobile) printf '%s\n' leg leg-tui leg-web leg-ui-supervisor leg-bridge ;;
        *) printf '%s\n' leg leg-tui leg-web leg-ui-supervisor ;;
    esac
}

release_ish_bundle_file_names() {
    release_ish_binary_names "${1:-generic}"
    printf '%s\n' "$(release_ish_manifest_name)" SHA256SUMS
}

# Read the ELF header directly so the check does not depend on `file` being
# installed on the runner: EI_CLASS 1 is ELF32, EI_DATA 1 is little-endian,
# and e_machine 3 is EM_386.
release_ish_validate_elf_i386() {
    local binary_path="${1:-}" magic="" elf_class="" elf_data="" machine=""

    [[ -n "${binary_path}" && -f "${binary_path}" ]] || {
        printf "release: iSH binary not found '%s'\n" "${binary_path}" >&2
        return 1
    }
    magic="$(od -An -tu1 -N4 -j0 "${binary_path}" | tr -s '[:space:]' ' ' | sed 's/^ //; s/ $//')"
    elf_class="$(od -An -tu1 -N1 -j4 "${binary_path}" | tr -d '[:space:]')"
    elf_data="$(od -An -tu1 -N1 -j5 "${binary_path}" | tr -d '[:space:]')"
    machine="$(od -An -tu1 -N2 -j18 "${binary_path}" | tr -s '[:space:]' ' ' | sed 's/^ //; s/ $//')"

    [[ "${magic}" == '127 69 76 70' ]] || {
        printf "release: '%s' is not an ELF executable\n" "${binary_path}" >&2
        return 1
    }
    [[ "${elf_class}" == '1' ]] || {
        printf "release: '%s' is not an ELF32 executable\n" "${binary_path}" >&2
        return 1
    }
    [[ "${elf_data}" == '1' ]] || {
        printf "release: '%s' is not a little-endian executable\n" "${binary_path}" >&2
        return 1
    }
    [[ "${machine}" == '3 0' ]] || {
        printf "release: '%s' is not an i386 executable\n" "${binary_path}" >&2
        return 1
    }
}

release_ish_write_manifest() {
    local version="${1:-}" bundle_dir="${2:-}" kind="${3:-generic}"
    local manifest_path="" name="" sha256="" size="" separator=""

    release_validate_version "${version}" || return 1
    release_ish_validate_kind "${kind}" || return 1
    [[ -d "${bundle_dir}" ]] || {
        printf "release: iSH bundle directory not found '%s'\n" "${bundle_dir}" >&2
        return 1
    }
    manifest_path="${bundle_dir}/$(release_ish_manifest_name)"
    {
        printf '{\n'
        printf '  "schema_version": 1,\n'
        if [[ "${kind}" != generic ]]; then
            printf '  "bundle_kind": "%s",\n' "${kind}"
        fi
        printf '  "leg_version": "%s",\n' "${version}"
        printf '  "target": "%s",\n' "$(release_ish_target)"
        printf '  "architecture": "i386",\n'
        printf '  "os": "linux",\n'
        printf '  "libc": "musl",\n'
        printf '  "host": "ish",\n'
        printf '  "alpine_release": "%s",\n' "$(release_ish_alpine_release)"
        printf '  "alpine_image": "%s",\n' "$(release_ish_alpine_image)"
        printf '  "docker_platform": "%s",\n' "$(release_ish_docker_platform)"
        printf '  "binaries": [\n'
        while read -r name; do
            sha256="$(cd -- "${bundle_dir}" && release_sha256_sum -- "${name}" | cut -d' ' -f1)"
            size="$(wc -c <"${bundle_dir}/${name}" | tr -d ' ')"
            printf '%b' "${separator}"
            printf '    {\n'
            printf '      "name": "%s",\n' "${name}"
            printf '      "version_command": "%s --version",\n' "${name}"
            printf '      "size": %s,\n' "${size}"
            printf '      "sha256": "%s"\n' "${sha256}"
            printf '    }'
            separator=",\n"
        done < <(release_ish_binary_names "${kind}")
        printf '\n  ]\n'
        printf '}\n'
    } >"${manifest_path}"
}

release_ish_validate_manifest() {
    local bundle_dir="${1:-}" expected_version="${2:-}" kind="${3:-generic}"
    local manifest_path="" expected_names=""
    manifest_path="${bundle_dir}/$(release_ish_manifest_name)"
    release_ish_validate_kind "${kind}" || return 1
    expected_names="$(release_ish_binary_names "${kind}" | paste -sd ' ' -)"

    [[ -f "${manifest_path}" ]] || {
        printf "release: iSH manifest not found '%s'\n" "${manifest_path}" >&2
        return 1
    }
    command -v node >/dev/null 2>&1 || {
        printf 'release: node is required to validate the iSH manifest\n' >&2
        return 1
    }

    node - "${manifest_path}" "${bundle_dir}" "${expected_version}" \
        "$(release_ish_target)" "$(release_ish_alpine_release)" \
        "$(release_ish_alpine_image)" "$(release_ish_docker_platform)" \
        "${kind}" "${expected_names}" <<'NODE'
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');

const [, , manifestPath, bundleDir, expectedVersion, expectedTarget, expectedAlpineRelease,
    expectedAlpineImage, expectedPlatform, kind, expectedNameList] = process.argv;

function fail(message) {
  console.error(`release: ${manifestPath}: ${message}`);
  process.exit(1);
}

let manifest;
try {
  manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
} catch (error) {
  fail(`invalid JSON: ${error.message}`);
}

if (manifest.schema_version !== 1) fail('schema_version must be 1');
if (kind === 'generic') {
  if (Object.hasOwn(manifest, 'bundle_kind')) fail('the generic bundle must not declare bundle_kind');
} else if (manifest.bundle_kind !== kind) {
  fail(`bundle_kind '${manifest.bundle_kind}' does not match '${kind}'`);
}
if (expectedVersion && manifest.leg_version !== expectedVersion) {
  fail(`leg_version '${manifest.leg_version}' does not match '${expectedVersion}'`);
}
if (manifest.target !== expectedTarget) {
  fail(`target '${manifest.target}' does not match '${expectedTarget}'`);
}
if (manifest.architecture !== 'i386') fail('architecture must be i386');
if (manifest.os !== 'linux') fail('os must be linux');
if (manifest.libc !== 'musl') fail('libc must be musl');
if (manifest.host !== 'ish') fail('host must be ish');
if (manifest.alpine_release !== expectedAlpineRelease) {
  fail(`alpine_release '${manifest.alpine_release}' does not match '${expectedAlpineRelease}'`);
}
if (manifest.alpine_image !== expectedAlpineImage) {
  fail(`alpine_image '${manifest.alpine_image}' does not match '${expectedAlpineImage}'`);
}
if (manifest.docker_platform !== expectedPlatform) {
  fail(`docker_platform '${manifest.docker_platform}' does not match '${expectedPlatform}'`);
}

const expectedNames = expectedNameList.split(' ');
if (!Array.isArray(manifest.binaries)) fail('binaries must be an array');
if (manifest.binaries.length !== expectedNames.length) {
  fail(`binaries must list exactly ${expectedNames.length} entries`);
}
for (const [index, name] of expectedNames.entries()) {
  const entry = manifest.binaries[index];
  if (!entry || entry.name !== name) fail(`binaries[${index}] must be '${name}'`);
  if (entry.version_command !== `${name} --version`) {
    fail(`binaries[${index}] must record '${name} --version'`);
  }
  if (!Number.isInteger(entry.size) || entry.size <= 0) {
    fail(`binaries[${index}] must record a positive size`);
  }
  if (!/^[0-9a-f]{64}$/.test(entry.sha256 || '')) {
    fail(`binaries[${index}] must record a sha256 digest`);
  }
  const binaryPath = path.join(bundleDir, name);
  if (!fs.existsSync(binaryPath)) fail(`binary '${name}' is missing from the bundle`);
  const bytes = fs.readFileSync(binaryPath);
  if (bytes.length !== entry.size) fail(`binary '${name}' size does not match the manifest`);
  const digest = crypto.createHash('sha256').update(bytes).digest('hex');
  if (digest !== entry.sha256) fail(`binary '${name}' digest does not match the manifest`);
}
NODE
}

release_ish_write_checksums() {
    local bundle_dir="${1:-}" kind="${2:-generic}" name=""
    local -a names=()

    release_ish_validate_kind "${kind}" || return 1
    [[ -d "${bundle_dir}" ]] || {
        printf "release: iSH bundle directory not found '%s'\n" "${bundle_dir}" >&2
        return 1
    }
    while read -r name; do
        names+=("${name}")
    done < <(release_ish_binary_names "${kind}")
    names+=("$(release_ish_manifest_name)")
    (
        cd -- "${bundle_dir}" || exit 1
        release_sha256_sum -- "${names[@]}"
    ) >"${bundle_dir}/SHA256SUMS"
}

release_ish_stage_bundle() {
    local version="${1:-}" binaries_dir="${2:-}" bundle_dir="${3:-}" kind="${4:-generic}"
    local name=""

    release_validate_version "${version}" || return 1
    release_ish_validate_kind "${kind}" || return 1
    [[ -d "${binaries_dir}" ]] || {
        printf "release: iSH binary directory not found '%s'\n" "${binaries_dir}" >&2
        return 1
    }
    [[ -n "${bundle_dir}" && ! -e "${bundle_dir}" ]] || {
        printf "release: iSH bundle directory must be a new path '%s'\n" "${bundle_dir}" >&2
        return 1
    }
    mkdir -p -- "${bundle_dir}" || return 1
    while read -r name; do
        [[ -f "${binaries_dir}/${name}" ]] || {
            printf "release: iSH binary '%s' missing from '%s'\n" "${name}" "${binaries_dir}" >&2
            return 1
        }
        cp -- "${binaries_dir}/${name}" "${bundle_dir}/${name}" || return 1
        chmod 755 "${bundle_dir}/${name}"
    done < <(release_ish_binary_names "${kind}")
    release_ish_write_manifest "${version}" "${bundle_dir}" "${kind}" || return 1
    release_ish_write_checksums "${bundle_dir}" "${kind}"
}

release_ish_verify_bundle() {
    local bundle_dir="${1:-}" expected_version="${2:-}" kind="${3:-generic}"
    local name="" actual="" expected="" listed=""

    release_ish_validate_kind "${kind}" || return 1
    [[ -d "${bundle_dir}" ]] || {
        printf "release: iSH bundle directory not found '%s'\n" "${bundle_dir}" >&2
        return 1
    }
    actual="$(cd -- "${bundle_dir}" && find . -mindepth 1 | sed 's|^\./||' | LC_ALL=C sort)"
    expected="$(release_ish_bundle_file_names "${kind}" | LC_ALL=C sort)"
    if [[ "${actual}" != "${expected}" ]]; then
        printf 'release: the iSH bundle must contain exactly the four binaries, the manifest, and SHA256SUMS\n' >&2
        printf 'release: expected:\n%s\nrelease: found:\n%s\n' "${expected}" "${actual}" >&2
        return 1
    fi
    while read -r name; do
        release_ish_validate_elf_i386 "${bundle_dir}/${name}" || return 1
    done < <(release_ish_binary_names "${kind}")
    (
        cd -- "${bundle_dir}" || exit 1
        release_sha256_check SHA256SUMS >/dev/null
    ) || {
        printf "release: the iSH bundle checksums do not verify\n" >&2
        return 1
    }
    # sha256sum marks binary-mode entries with a leading '*'; the file names
    # themselves never contain whitespace.
    listed="$(awk '{print $2}' "${bundle_dir}/SHA256SUMS" | sed 's/^\*//' | LC_ALL=C sort)"
    expected="$( { release_ish_binary_names "${kind}"; printf '%s\n' "$(release_ish_manifest_name)"; } | LC_ALL=C sort)"
    [[ "${listed}" == "${expected}" ]] || {
        printf 'release: the iSH SHA256SUMS must cover every bundle file except itself\n' >&2
        return 1
    }
    release_ish_validate_manifest "${bundle_dir}" "${expected_version}" "${kind}"
}

# Fixed metadata, sorted entries, and a timestamp-free gzip stream make the
# archive byte-for-byte reproducible for identical inputs.
release_ish_write_archive() {
    local bundle_dir="${1:-}" archive_path="${2:-}" kind="${3:-generic}"
    local name=""
    local -a entries=()

    [[ -d "${bundle_dir}" && -n "${archive_path}" ]] || {
        printf 'release: the iSH bundle needs a directory and an archive path\n' >&2
        return 1
    }
    while read -r name; do
        entries+=("${name}")
    done < <(release_ish_bundle_file_names "${kind}" | LC_ALL=C sort)
    tar --sort=name --owner=0 --group=0 --numeric-owner --mtime='@0' --format=gnu \
        -C "${bundle_dir}" -cf - -- "${entries[@]}" \
        | gzip -n -9 >"${archive_path}"
}

release_ish_bundle() {
    local version="${1:-}" binaries_dir="${2:-}" archive_path="${3:-}" kind="${4:-generic}"
    local staging="" status=0

    release_validate_version "${version}" || return 1
    release_ish_validate_kind "${kind}" || return 1
    [[ -n "${archive_path}" ]] || {
        printf 'release: the iSH bundle needs an archive path\n' >&2
        return 1
    }
    staging="$(mktemp -d)" || return 1
    release_ish_stage_bundle "${version}" "${binaries_dir}" "${staging}/bundle" "${kind}" || status="$?"
    if (( status == 0 )); then
        release_ish_verify_bundle "${staging}/bundle" "${version}" "${kind}" || status="$?"
    fi
    if (( status == 0 )); then
        release_ish_write_archive "${staging}/bundle" "${archive_path}" "${kind}" || status="$?"
    fi
    rm -rf -- "${staging}"
    return "${status}"
}

release_ish_verify_archive() {
    local archive_path="${1:-}" expected_version="${2:-}" kind="${3:-generic}"
    local staging="" status=0

    [[ -f "${archive_path}" ]] || {
        printf "release: iSH archive not found '%s'\n" "${archive_path}" >&2
        return 1
    }
    staging="$(mktemp -d)" || return 1
    tar -xzf "${archive_path}" -C "${staging}" || status="$?"
    if (( status == 0 )); then
        release_ish_verify_bundle "${staging}" "${expected_version}" "${kind}" || status="$?"
    fi
    rm -rf -- "${staging}"
    return "${status}"
}

release_ish_manifest_version_commands() {
    local manifest_path="${1:-}"

    [[ -f "${manifest_path}" ]] || {
        printf "release: iSH manifest not found '%s'\n" "${manifest_path}" >&2
        return 1
    }
    node -e '
const fs = require("node:fs");
const manifest = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
for (const entry of manifest.binaries) console.log(entry.version_command);
' "${manifest_path}"
}

# `leg` and `leg-bridge` are built from the release crate, so they have to
# report the release version. The companions keep their own crate versions,
# so they only have to report a semver, the same contract the desktop release
# rows enforce for the very same binaries.
release_ish_verify_version_output() {
    local name="${1:-}" expected_version="${2:-}" output="${3:-}"

    [[ -n "${name}" && -n "${expected_version}" ]] || return 1
    if [[ "${name}" == "leg" || "${name}" == "leg-bridge" ]]; then
        if grep -qxF "${name} ${expected_version}" <<<"${output}"; then
            return 0
        fi
        printf "release: '%s --version' did not report '%s %s'\n" \
            "${name}" "${name}" "${expected_version}" >&2
        return 1
    fi
    if grep -qxE "${name} [0-9]+\.[0-9]+\.[0-9]+" <<<"${output}"; then
        return 0
    fi
    printf "release: '%s --version' did not report a semver version\n" "${name}" >&2
    return 1
}

# The smoke transcript echoes "+ leg-bridge --help" before the usage, so only
# the usage line itself proves that the bridge started.
release_ish_verify_bridge_help() {
    if grep -qxF 'usage: leg-bridge [--version|-V] [--help|-h]' <<<"${1:-}"; then
        return 0
    fi
    printf "release: 'leg-bridge --help' did not print the bridge usage\n" >&2
    return 1
}

# Run the bundle in the pinned i386 Alpine image. The manifest records the
# target and the exact command for each binary; the harness runs those
# commands and checks that each one reports a version. The mobile bundle also
# has to print the leg-bridge usage, the command a mobile Skill starts from.
release_ish_smoke() {
    local archive_path="${1:-}" expected_version="${2:-}" kind="${3:-generic}"
    local staging="" status=0 manifest="" volume="" output="" name=""
    local -a commands=()

    release_ish_validate_kind "${kind}" || return 1
    [[ -f "${archive_path}" ]] || {
        printf "release: iSH archive not found '%s'\n" "${archive_path}" >&2
        return 1
    }
    command -v docker >/dev/null 2>&1 || {
        printf 'release: docker is required for the iSH smoke test\n' >&2
        return 1
    }
    staging="$(mktemp -d)" || return 1
    tar -xzf "${archive_path}" -C "${staging}" || status="$?"
    if (( status == 0 )); then
        release_ish_verify_bundle "${staging}" "${expected_version}" "${kind}" || status="$?"
    fi
    if (( status == 0 )); then
        manifest="${staging}/$(release_ish_manifest_name)"
        mapfile -t commands < <(release_ish_manifest_version_commands "${manifest}")
        if (( ${#commands[@]} == 0 )); then
            printf 'release: the iSH manifest records no version commands\n' >&2
            status=1
        fi
        if [[ "${kind}" == ios-mobile ]]; then
            commands+=("leg-bridge --help")
        fi
    fi
    if (( status == 0 )); then
        volume="$(cd -- "${staging}" && pwd)"
        printf 'iSH smoke: target %s\n' "$(release_ish_target)"
        printf 'iSH smoke: image %s (%s)\n' "$(release_ish_alpine_image)" "$(release_ish_docker_platform)"
        for name in "${commands[@]}"; do
            printf 'iSH smoke: command %s\n' "${name}"
        done
        output="$(docker run --rm --platform "$(release_ish_docker_platform)" \
            --volume "${volume}:/bundle:ro" "$(release_ish_alpine_image)" \
            sh -c 'cd /bundle && PATH=/bundle:$PATH && set -e
                for command in "$@"; do
                    echo "+ ${command}"
                    sh -c "${command}"
                done' ish-smoke "${commands[@]}")" || status="$?"
    fi
    if (( status == 0 )) && [[ -n "${expected_version}" ]]; then
        while read -r name; do
            release_ish_verify_version_output "${name}" "${expected_version}" "${output}" || status=1
        done < <(release_ish_binary_names "${kind}")
    fi
    if (( status == 0 )) && [[ "${kind}" == ios-mobile ]]; then
        release_ish_verify_bridge_help "${output}" || status=1
    fi
    rm -rf -- "${staging}"
    return "${status}"
}

release_npm_write_checksums() {
    local tarball_dir="${1:-}" checksum_path="${2:-}" checksum_dir="" checksum_name=""
    local tarball=""
    local -a tarballs=() tarball_names=()

    [[ -d "${tarball_dir}" && -n "${checksum_path}" ]] || {
        printf 'release: npm checksum inputs are incomplete\n' >&2
        return 1
    }
    tarballs=("${tarball_dir}"/*.tgz)
    [[ -f "${tarballs[0]}" ]] || {
        printf "release: no npm tarballs found in '%s'\n" "${tarball_dir}" >&2
        return 1
    }
    for tarball in "${tarballs[@]}"; do
        tarball_names+=("${tarball##*/}")
    done
    checksum_dir="$(cd -- "$(dirname -- "${checksum_path}")" && pwd)"
    checksum_name="$(basename -- "${checksum_path}")"
    (cd -- "${tarball_dir}" && release_sha256_sum -- "${tarball_names[@]}") \
        >"${checksum_dir}/${checksum_name}"
    (cd -- "${tarball_dir}" && release_sha256_check "${checksum_dir}/${checksum_name}")
}

release_usage() {
    cat >&2 <<'EOF'
usage:
  scripts/release.sh next-version [latest-tag] [minor|patch]
  scripts/release.sh next-tag [latest-tag] [minor|patch]
  scripts/release.sh create-tag
  scripts/release.sh manifest-version [path]
  scripts/release.sh lockfile-version [path]
  scripts/release.sh verify-tag-matches-manifest <tag> [manifest] [lockfile]
  scripts/release.sh generate-changelog [output-path]
  scripts/release.sh generate-release-notes <tag>
  scripts/release.sh npm-package-directories
  scripts/release.sh stage-npm-packages <version> <archive-dir> <output-dir>
  scripts/release.sh verify-npm-packages <version> <package-dir>
  scripts/release.sh verify-npm-tarballs <tarball-dir>
  scripts/release.sh npm-checksums <tarball-dir> <checksum-path>
  scripts/release.sh publish-npm-packages <version> <tarball-dir> [registry-url] [wait-seconds] [poll-seconds] [dist-tag]
  scripts/release.sh prepare-github-release <repository> <tag>
  scripts/release.sh validate-npm-dist-tag-version <npm-version>
  scripts/release.sh select-promotion-version <repository> [version] [registry-url]
  scripts/release.sh promote-release <repository> [version] [registry-url]
  scripts/release.sh ish-bundle <version> <binaries-dir> <archive-path>
  scripts/release.sh verify-ish-bundle <bundle-dir> [version]
  scripts/release.sh verify-ish-archive <archive-path> [version]
  scripts/release.sh ish-smoke <archive-path> [version]
  scripts/release.sh ish-mobile-bundle <version> <binaries-dir> <archive-path>
  scripts/release.sh verify-ish-mobile-bundle <bundle-dir> [version]
  scripts/release.sh verify-ish-mobile-archive <archive-path> [version]
  scripts/release.sh ish-mobile-smoke <archive-path> [version]
  scripts/release.sh third-party-notices
  scripts/release.sh verify-third-party-notices
  scripts/release.sh web-trial-notices <target-triple>
  scripts/release.sh tui-trial-notices <target-triple>
  scripts/release.sh ish-mobile-notices <target-triple> [source-root]
EOF
}

release_main() {
    local command="${1:-}"
    shift || true

    case "${command}" in
        next-version)
            release_next_version "${1:-}" "${2:-patch}"
            ;;
        next-tag)
            release_next_tag "${1:-}" "${2:-patch}"
            ;;
        create-tag)
            release_create_tag
            ;;
        manifest-version)
            release_manifest_version "${1:-Cargo.toml}"
            ;;
        lockfile-version)
            release_lockfile_version "${1:-Cargo.lock}"
            ;;
        verify-tag-matches-manifest)
            release_verify_tag_matches_manifest "${1:-}" "${2:-Cargo.toml}" "${3:-Cargo.lock}"
            ;;
        generate-changelog)
            release_generate_changelog "${1:-CHANGELOG.md}"
            ;;
        generate-release-notes)
            release_generate_release_notes "${1:-}"
            ;;
        npm-package-directories)
            release_npm_package_directories
            ;;
        stage-npm-packages)
            release_npm_stage_packages "${1:-}" "${2:-}" "${3:-}"
            ;;
        verify-npm-packages)
            release_npm_validate_package_set "${1:-}" "${2:-}"
            ;;
        verify-npm-tarballs)
            release_npm_verify_tarballs "${1:-}"
            ;;
        npm-checksums)
            release_npm_write_checksums "${1:-}" "${2:-}"
            ;;
        publish-npm-packages)
            release_npm_publish_tarballs "${1:-}" "${2:-}" "${3:-}" "${4:-}" "${5:-}" "${6:-}"
            ;;
        prepare-github-release)
            release_github_prepare_release "${1:-}" "${2:-}"
            ;;
        validate-npm-dist-tag-version)
            release_validate_npm_dist_tag_version "${1:-}"
            ;;
        select-promotion-version)
            release_select_promotion_version "${1:-}" "${2:-}" "${3:-}"
            ;;
        promote-release)
            release_promote_release "${1:-}" "${2:-}" "${3:-}"
            ;;
        ish-bundle)
            release_ish_bundle "${1:-}" "${2:-}" "${3:-}"
            ;;
        verify-ish-bundle)
            release_ish_verify_bundle "${1:-}" "${2:-}"
            ;;
        verify-ish-archive)
            release_ish_verify_archive "${1:-}" "${2:-}"
            ;;
        ish-smoke)
            release_ish_smoke "${1:-}" "${2:-}"
            ;;
        ish-mobile-bundle)
            release_ish_bundle "${1:-}" "${2:-}" "${3:-}" "$(release_ish_mobile_bundle_kind)"
            ;;
        verify-ish-mobile-bundle)
            release_ish_verify_bundle "${1:-}" "${2:-}" "$(release_ish_mobile_bundle_kind)"
            ;;
        verify-ish-mobile-archive)
            release_ish_verify_archive "${1:-}" "${2:-}" "$(release_ish_mobile_bundle_kind)"
            ;;
        ish-mobile-smoke)
            release_ish_smoke "${1:-}" "${2:-}" "$(release_ish_mobile_bundle_kind)"
            ;;
        third-party-notices)
            release_third_party_notices_generate
            ;;
        verify-third-party-notices)
            release_third_party_notices_check
            ;;
        web-trial-notices)
            release_web_trial_notices_generate "${1:-}"
            ;;
        tui-trial-notices)
            release_tui_trial_notices_generate "${1:-}"
            ;;
        ish-mobile-notices)
            release_ish_mobile_notices_generate "${1:-}" "${2:-}"
            ;;
        *)
            release_usage
            return 1
            ;;
    esac
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    release_main "$@"
fi
