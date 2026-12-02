#!/usr/bin/env bash
# Build reproducible release tarballs, verify version tags, and generate SHA256SUMS.
#
# Usage:
#   scripts/package-release.sh version
#   scripts/package-release.sh check-version <tag>
#   scripts/package-release.sh bundle --version <tag> --target <triple> --binary <path> --out <dir> [--variant <name>] [--max-size-bytes <N>]
#   scripts/package-release.sh checksums <dir>
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STAGE_DIR=""

cleanup() {
    if [ -n "${STAGE_DIR}" ]; then
        rm -rf "${STAGE_DIR}"
    fi
}
trap cleanup EXIT

die() {
    echo "package-release: error: $*" >&2
    exit 1
}

validate_token() {
    local label="$1"
    local value="$2"
    case "${value}" in
        ""|*/*|*..*|*[[:space:]]*)
            die "${label} contains invalid characters: '${value}'"
            ;;
    esac
}

workspace_version() {
    awk '
        /^\[workspace\.package\]/ { in_sec = 1; next }
        /^\[/ { in_sec = 0 }
        in_sec && /^[[:space:]]*version[[:space:]]*=[[:space:]]*"/ {
            sub(/^[^"]*"/, "")
            sub(/".*$/, "")
            print
            exit
        }
    ' "${REPO_ROOT}/Cargo.toml"
}

cmd_check_version() {
    [ "$#" -eq 1 ] || die "usage: $0 check-version <tag>"
    local tag="$1"
    local version
    version="$(workspace_version)"
    [ -n "${version}" ] || die "could not read [workspace.package] version from Cargo.toml"
    local expected="v${version}"
    if [ "${tag}" != "${expected}" ]; then
        die "tag '${tag}' does not match Cargo.toml workspace version '${expected}'"
    fi
    echo "${version}"
}

cmd_bundle() {
    local version=""
    local target=""
    local binary=""
    local out_dir=""
    local variant=""
    local max_size_bytes=0

    while [ "$#" -gt 0 ]; do
        case "$1" in
            --version)
                version="${2:-}"
                shift 2
                ;;
            --target)
                target="${2:-}"
                shift 2
                ;;
            --binary)
                binary="${2:-}"
                shift 2
                ;;
            --out)
                out_dir="${2:-}"
                shift 2
                ;;
            --variant)
                variant="${2:-}"
                shift 2
                ;;
            --max-size-bytes)
                max_size_bytes="${2:-}"
                shift 2
                ;;
            *)
                die "unknown bundle argument: $1"
                ;;
        esac
    done

    [ -n "${version}" ] || die "--version is required"
    [ -n "${target}" ] || die "--target is required"
    [ -n "${binary}" ] || die "--binary is required"
    [ -n "${out_dir}" ] || die "--out is required"
    [ -f "${binary}" ] || die "binary not found: ${binary}"
    validate_token "--version" "${version}"
    validate_token "--target" "${target}"
    if [ -n "${variant}" ]; then
        validate_token "--variant" "${variant}"
    fi

    case "${max_size_bytes}" in
        ''|*[!0-9]*) die "--max-size-bytes must be a non-negative integer" ;;
    esac

    local bin_size
    bin_size="$(wc -c < "${binary}" | tr -d '[:space:]')"
    [ "${bin_size}" -gt 0 ] || die "binary is empty: ${binary}"
    if [ "${max_size_bytes}" -gt 0 ] && [ "${bin_size}" -gt "${max_size_bytes}" ]; then
        die "binary ${binary} is ${bin_size} bytes, exceeding limit ${max_size_bytes} bytes"
    fi

    local stem="minisatip-rs-${version}-${target}"
    if [ -n "${variant}" ] && [ "${variant}" != "standard" ]; then
        stem="${stem}-${variant}"
    fi

    local epoch="${SOURCE_DATE_EPOCH:-}"
    if [ -z "${epoch}" ]; then
        epoch="$(git -C "${REPO_ROOT}" show -s --format=%ct HEAD 2>/dev/null || echo 0)"
    fi

    mkdir -p "${out_dir}"
    STAGE_DIR="$(mktemp -d)"

    local root="${STAGE_DIR}/${stem}"
    mkdir -p "${root}/html" "${root}/packaging"

    cp "${binary}" "${root}/minisatip"
    chmod 0755 "${root}/minisatip"

    cp -R "${REPO_ROOT}/html/." "${root}/html/"
    find "${root}/html" -type d -exec chmod 0755 {} +
    find "${root}/html" -type f -exec chmod 0644 {} +

    cp "${REPO_ROOT}/packaging/minisatip-rs.service" "${root}/packaging/minisatip-rs.service"
    cp "${REPO_ROOT}/packaging/minisatip.conf.example" "${root}/packaging/minisatip.conf.example"
    chmod 0644 "${root}/packaging/minisatip-rs.service" "${root}/packaging/minisatip.conf.example"

    cp "${REPO_ROOT}/README.md" "${root}/README.md"
    cp "${REPO_ROOT}/LICENSE" "${root}/LICENSE"
    chmod 0644 "${root}/README.md" "${root}/LICENSE"

    local archive="${out_dir}/${stem}.tar.gz"
    tar --sort=name \
        --mtime="@${epoch}" \
        --owner=0 \
        --group=0 \
        --numeric-owner \
        -cf - -C "${STAGE_DIR}" "${stem}" | gzip -9n > "${archive}"
    rm -rf "${STAGE_DIR}"
    STAGE_DIR=""

    local tar_size
    tar_size="$(wc -c < "${archive}" | tr -d '[:space:]')"
    echo "packaged ${archive} (binary: ${bin_size} bytes, archive: ${tar_size} bytes)"
}

cmd_checksums() {
    [ "$#" -eq 1 ] || die "usage: $0 checksums <dir>"
    local dir="$1"
    [ -d "${dir}" ] || die "directory not found: ${dir}"

    local archives=()
    while IFS= read -r name; do
        archives+=("${name}")
    done < <(cd "${dir}" && LC_ALL=C ls -1 minisatip-rs-*.tar.gz 2>/dev/null || true)

    [ "${#archives[@]}" -gt 0 ] || die "no minisatip-rs-*.tar.gz archives found in ${dir}"

    (
        cd "${dir}"
        sha256sum "${archives[@]}" > SHA256SUMS
        sha256sum -c SHA256SUMS >/dev/null
    )
    echo "wrote and verified ${dir}/SHA256SUMS (${#archives[@]} archives)"
}

[ "$#" -ge 1 ] || die "subcommand required: version | check-version | bundle | checksums"
subcmd="$1"
shift
case "${subcmd}" in
    version)
        [ "$#" -eq 0 ] || die "usage: $0 version"
        version="$(workspace_version)"
        [ -n "${version}" ] || die "could not read [workspace.package] version from Cargo.toml"
        echo "${version}"
        ;;
    check-version) cmd_check_version "$@" ;;
    bundle) cmd_bundle "$@" ;;
    checksums) cmd_checksums "$@" ;;
    *) die "unknown subcommand: ${subcmd}" ;;
esac
