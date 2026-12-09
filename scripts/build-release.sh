#!/bin/sh
set -eu

# Reproducible release build and tarball packaging script for xdev.
# Builds the `xdev` binary, verifies static linkage on Linux musl targets,
# packages a deterministic `.tar.gz` containing strictly `bin/xdev`, updates
# `<out-dir>/SHA256SUMS`, and writes `<out-dir>/xdev-<asset-key>.json`.

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH='' cd -- "${SCRIPT_DIR}/.." && pwd)

TARGET=""
OUT_DIR="dist"
SKIP_STATIC_CHECK=0
ALLOW_GLIBC_DEV=0
OFFLINE=0
EXPECTED_VERSION=""

TMP_SUMS=""
TMP_SUMS_SORTED=""
TMP_TARBALL=""
FALLBACK_LOCK_DIR=""

cleanup() {
    [ -n "${TMP_SUMS}" ] && rm -f "${TMP_SUMS}" 2>/dev/null || true
    [ -n "${TMP_SUMS_SORTED}" ] && rm -f "${TMP_SUMS_SORTED}" 2>/dev/null || true
    [ -n "${TMP_TARBALL}" ] && rm -f "${TMP_TARBALL}" 2>/dev/null || true
    [ -n "${FALLBACK_LOCK_DIR}" ] && rmdir "${FALLBACK_LOCK_DIR}" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

usage() {
    cat >&2 <<'EOF'
Usage: scripts/build-release.sh [--target <triple>] [--out-dir <dir>]
       [--expected-version <ver>] [--allow-glibc-dev] [--skip-static-check] [--offline]

Options:
  --target <triple>          Rust release target triple (x86_64-unknown-linux-musl,
                             aarch64-unknown-linux-musl, x86_64-apple-darwin,
                             aarch64-apple-darwin). Defaults to host target.
  --out-dir <dir>            Output directory for tarballs, SHA256SUMS, and JSON metadata
                             (default: dist).
  --expected-version <ver>   Execute the built binary with --version and assert it prints
                             "xdev <ver>".
  --allow-glibc-dev          Allow local Linux *-unknown-linux-gnu targets for offline
                             development dry runs (emits warning; never for releases).
  --skip-static-check        Skip static linkage verification on *-unknown-linux-musl targets.
  --offline                  Pass --offline to cargo build.
  -h, --help                 Show this help message.
EOF
}

die() {
    printf 'build-release.sh: %s\n' "$1" >&2
    exit 1
}

detect_host_target() {
    if command -v rustc >/dev/null 2>&1; then
        host=$(rustc -vV 2>/dev/null | awk '/^host:/ {print $2; exit}')
        if [ -n "${host}" ]; then
            printf '%s' "${host}"
            return 0
        fi
    fi
    raw_os=$(uname -s)
    raw_arch=$(uname -m)
    case "${raw_os}:${raw_arch}" in
        Linux:x86_64|Linux:amd64) printf 'x86_64-unknown-linux-gnu' ;;
        Linux:aarch64|Linux:arm64) printf 'aarch64-unknown-linux-gnu' ;;
        Darwin:x86_64|Darwin:amd64) printf 'x86_64-apple-darwin' ;;
        Darwin:aarch64|Darwin:arm64) printf 'aarch64-apple-darwin' ;;
        *) die "unable to determine host target for ${raw_os}/${raw_arch}" ;;
    esac
}

map_target_to_asset_key() {
    case "$1" in
        x86_64-unknown-linux-musl) printf 'linux-x86_64' ;;
        aarch64-unknown-linux-musl) printf 'linux-aarch64' ;;
        x86_64-apple-darwin) printf 'macos-x86_64' ;;
        aarch64-apple-darwin) printf 'macos-aarch64' ;;
        x86_64-unknown-linux-gnu)
            if [ "${ALLOW_GLIBC_DEV}" -eq 1 ]; then
                printf 'build-release.sh: WARNING: allowing glibc dev target %s (not for production releases)\n' "$1" >&2
                printf 'linux-x86_64'
            else
                die "refusing glibc target '$1' for release build (use --target x86_64-unknown-linux-musl or pass --allow-glibc-dev for local dry runs)"
            fi
            ;;
        aarch64-unknown-linux-gnu)
            if [ "${ALLOW_GLIBC_DEV}" -eq 1 ]; then
                printf 'build-release.sh: WARNING: allowing glibc dev target %s (not for production releases)\n' "$1" >&2
                printf 'linux-aarch64'
            else
                die "refusing glibc target '$1' for release build (use --target aarch64-unknown-linux-musl or pass --allow-glibc-dev for local dry runs)"
            fi
            ;;
        *) die "unsupported release target triple '$1'" ;;
    esac
}

check_target_installed() {
    triple="$1"
    if command -v rustup >/dev/null 2>&1; then
        if ! rustup target list --installed 2>/dev/null | grep -Fx -- "${triple}" >/dev/null 2>&1; then
            die "Rust target '${triple}' is not installed locally (install manually via: rustup target add ${triple})"
        fi
    fi
}

verify_static_musl_binary() {
    bin="$1"
    checked=0
    if command -v file >/dev/null 2>&1; then
        file_out=$(file "${bin}" 2>/dev/null || true)
        case "${file_out}" in
            *"dynamically linked"*|*"interpreter "*)
                die "expected static musl binary, but 'file' reported dynamic linkage: ${file_out}"
                ;;
            *"statically linked"*|*"static-pie linked"*)
                checked=1
                ;;
            *)
                die "could not confirm static linkage from 'file' output: ${file_out}"
                ;;
        esac
    fi
    if command -v ldd >/dev/null 2>&1; then
        ldd_out=$(ldd "${bin}" 2>&1 || true)
        case "${ldd_out}" in
            *"not a dynamic executable"*|*"statically linked"*)
                checked=1
                ;;
            *".so"*)
                die "expected static musl binary, but 'ldd' reported shared libraries: ${ldd_out}"
                ;;
        esac
    fi
    if [ "${checked}" -eq 0 ]; then
        die "cannot verify static linkage: neither 'file' nor 'ldd' is installed (pass --skip-static-check to override)"
    fi
}

verify_expected_version() {
    bin="$1"
    expected="xdev $2"
    actual=$("${bin}" --version) || die "failed to execute '${bin} --version'"
    if [ "${actual}" != "${expected}" ]; then
        die "built binary version mismatch: expected '${expected}', got '${actual}'"
    fi
}

package_and_verify_tarball() {
    bin_path="$1"
    tarball_path="$2"
    repo_root="$3"
    target="$4"
    asset_key="$5"
    expected_version="$6"
    meta_json_path="$7"

    command -v python3 >/dev/null 2>&1 || die "python3 is required to package deterministic release tarballs"

    parent_dir=$(dirname -- "${tarball_path}")
    TMP_TARBALL="${parent_dir}/.xdev-${asset_key}.tar.gz.tmp.$$"
    rm -f "${TMP_TARBALL}"

    python3 - "${bin_path}" "${TMP_TARBALL}" "${repo_root}" "${target}" "${asset_key}" "${expected_version}" "${meta_json_path}" "$(basename -- "${tarball_path}")" <<'PY'
import gzip
import hashlib
import io
import json
import os
import pathlib
import sys
import tarfile
import tomllib

bin_path = pathlib.Path(sys.argv[1])
tmp_tar_path = pathlib.Path(sys.argv[2])
repo_root = pathlib.Path(sys.argv[3])
target = sys.argv[4]
asset_key = sys.argv[5]
expected_version = sys.argv[6]
meta_json_path = pathlib.Path(sys.argv[7])
archive_name = sys.argv[8]

if bin_path.is_symlink() or not bin_path.is_file():
    sys.exit(f"build-release.sh: binary must be a non-symlink regular file: {bin_path}")

raw_bin = bin_path.read_bytes()
if not raw_bin:
    sys.exit(f"build-release.sh: binary is empty: {bin_path}")
bin_sha = hashlib.sha256(raw_bin).hexdigest()
bin_size = len(raw_bin)

tar_buf = io.BytesIO()
with tarfile.open(fileobj=tar_buf, mode="w", format=tarfile.USTAR_FORMAT) as tf:
    info = tarfile.TarInfo(name="bin/xdev")
    info.size = bin_size
    info.mode = 0o755
    info.mtime = 0
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    tf.addfile(info, io.BytesIO(raw_bin))

gz_buf = io.BytesIO()
with gzip.GzipFile(filename="", mode="wb", fileobj=gz_buf, compresslevel=9, mtime=0) as gz:
    gz.write(tar_buf.getvalue())

compressed = gz_buf.getvalue()
tmp_tar_path.write_bytes(compressed)

with tarfile.open(tmp_tar_path, mode="r:gz") as vf:
    members = vf.getmembers()
    if len(members) != 1:
        sys.exit(f"build-release.sh: expected 1 tar member, got {len(members)}")
    m = members[0]
    if m.name != "bin/xdev" or not m.isreg():
        sys.exit(f"build-release.sh: unexpected tar member {m.name!r} (type={m.type!r})")
    extracted = vf.extractfile(m).read()
    if len(extracted) != bin_size or hashlib.sha256(extracted).hexdigest() != bin_sha:
        sys.exit("build-release.sh: packaged bin/xdev payload mismatch during self-verification")

version = expected_version
if not version:
    with open(repo_root / "Cargo.toml", "rb") as fh:
        cargo_toml = tomllib.load(fh)
    version = cargo_toml["workspace"]["package"]["version"]

tar_sha = hashlib.sha256(compressed).hexdigest()
tar_bytes = len(compressed)

if meta_json_path.is_symlink():
    sys.exit(f"build-release.sh: refusing symlinked metadata output {meta_json_path}")

tmp_meta = meta_json_path.parent / f".{meta_json_path.name}.tmp.{os.getpid()}"
tmp_meta.write_text(
    json.dumps(
        {
            "target": target,
            "asset_key": asset_key,
            "version": version,
            "archive": archive_name,
            "sha256": tar_sha,
            "bytes": tar_bytes,
        },
        indent=2,
    )
    + "\n",
    encoding="utf-8",
)
tmp_meta.replace(meta_json_path)
PY

    mv -f "${TMP_TARBALL}" "${tarball_path}"
    TMP_TARBALL=""
}

compute_sha256() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "${file}" | awk '{print $1}' | tr 'A-Z' 'a-z'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "${file}" | awk '{print $1}' | tr 'A-Z' 'a-z'
    else
        die "neither sha256sum nor shasum is installed"
    fi
}

write_sha256sums_unlocked() {
    out_dir="$1"
    archive_name="$2"
    digest="$3"
    sums_path="${out_dir}/SHA256SUMS"

    if [ -L "${sums_path}" ]; then
        die "refusing to update symlinked '${sums_path}'"
    fi

    TMP_SUMS="${out_dir}/.SHA256SUMS.tmp.$$"
    TMP_SUMS_SORTED="${out_dir}/.SHA256SUMS.sorted.$$"
    rm -f "${TMP_SUMS}" "${TMP_SUMS_SORTED}"

    if [ -f "${sums_path}" ]; then
        awk -v target="${archive_name}" 'NF >= 2 && $2 != target { print }' "${sums_path}" > "${TMP_SUMS}"
    else
        : > "${TMP_SUMS}"
    fi
    printf '%s  %s\n' "${digest}" "${archive_name}" >> "${TMP_SUMS}"
    LC_ALL=C sort -k2,2 "${TMP_SUMS}" > "${TMP_SUMS_SORTED}"
    mv -f "${TMP_SUMS_SORTED}" "${sums_path}"
    rm -f "${TMP_SUMS}"
    TMP_SUMS=""
    TMP_SUMS_SORTED=""
}

update_sha256sums() {
    out_dir="$1"
    archive_name="$2"
    digest="$3"

    if [ -L "${out_dir}/SHA256SUMS" ]; then
        die "refusing to update symlinked '${out_dir}/SHA256SUMS'"
    fi

    if command -v flock >/dev/null 2>&1; then
        (
            trap cleanup EXIT
            flock 9
            write_sha256sums_unlocked "${out_dir}" "${archive_name}" "${digest}"
        ) 9<"${out_dir}"
        return 0
    fi

    lock_dir="${out_dir}/.SHA256SUMS.lock.d"
    attempts=0
    while ! mkdir "${lock_dir}" 2>/dev/null; do
        attempts=$((attempts + 1))
        if [ "${attempts}" -ge 60 ]; then
            die "timed out waiting for SHA256SUMS lock '${lock_dir}'"
        fi
        sleep 1
    done
    FALLBACK_LOCK_DIR="${lock_dir}"
    write_sha256sums_unlocked "${out_dir}" "${archive_name}" "${digest}"
    rmdir "${lock_dir}"
    FALLBACK_LOCK_DIR=""
}

parse_args() {
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --target)
                [ "$#" -ge 2 ] || die "--target requires a value"
                TARGET="$2"
                shift 2
                ;;
            --out-dir)
                [ "$#" -ge 2 ] || die "--out-dir requires a value"
                OUT_DIR="$2"
                shift 2
                ;;
            --expected-version)
                [ "$#" -ge 2 ] || die "--expected-version requires a value"
                EXPECTED_VERSION="$2"
                shift 2
                ;;
            --allow-glibc-dev)
                ALLOW_GLIBC_DEV=1
                shift
                ;;
            --skip-static-check)
                SKIP_STATIC_CHECK=1
                shift
                ;;
            --offline)
                OFFLINE=1
                shift
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                die "unknown argument '$1'"
                ;;
        esac
    done
}

main() {
    parse_args "$@"

    explicit_target=0
    if [ -n "${TARGET}" ]; then
        explicit_target=1
        check_target_installed "${TARGET}"
    else
        TARGET=$(detect_host_target)
    fi

    asset_key=$(map_target_to_asset_key "${TARGET}")
    archive_name="xdev-${asset_key}.tar.gz"
    mkdir -p "${OUT_DIR}"
    abs_out_dir=$(CDPATH='' cd -- "${OUT_DIR}" && pwd)
    tarball_path="${abs_out_dir}/${archive_name}"
    meta_json_path="${abs_out_dir}/xdev-${asset_key}.json"

    [ -L "${tarball_path}" ] && die "refusing symlinked output tarball '${tarball_path}'"

    if [ -n "${CARGO_TARGET_DIR:-}" ]; then
        target_dir="${CARGO_TARGET_DIR}"
    else
        target_dir="${REPO_ROOT}/target"
    fi

    export CARGO_INCREMENTAL=0
    export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-0}"

    if [ "${explicit_target}" -eq 1 ]; then
        if [ "${OFFLINE}" -eq 1 ]; then
            cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release --locked --offline --bin xdev --target "${TARGET}"
        else
            cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release --locked --bin xdev --target "${TARGET}"
        fi
        bin_path="${target_dir}/${TARGET}/release/xdev"
    else
        if [ "${OFFLINE}" -eq 1 ]; then
            cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release --locked --offline --bin xdev
        else
            cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release --locked --bin xdev
        fi
        bin_path="${target_dir}/release/xdev"
    fi

    [ -f "${bin_path}" ] || die "expected built binary at '${bin_path}'"

    case "${TARGET}" in
        *-unknown-linux-musl)
            if [ "${SKIP_STATIC_CHECK}" -eq 0 ]; then
                verify_static_musl_binary "${bin_path}"
            fi
            ;;
    esac

    if [ -n "${EXPECTED_VERSION}" ]; then
        verify_expected_version "${bin_path}" "${EXPECTED_VERSION}"
    fi

    package_and_verify_tarball \
        "${bin_path}" \
        "${tarball_path}" \
        "${REPO_ROOT}" \
        "${TARGET}" \
        "${asset_key}" \
        "${EXPECTED_VERSION}" \
        "${meta_json_path}"

    digest=$(compute_sha256 "${tarball_path}")
    update_sha256sums "${abs_out_dir}" "${archive_name}" "${digest}"

    printf 'Built and packaged %s (%s)\n' "${tarball_path}" "${digest}" >&2
}

main "$@"
