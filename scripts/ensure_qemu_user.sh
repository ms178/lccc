#!/usr/bin/env bash
# ensure_qemu_user.sh — (re)provision the pinned QEMU user-mode emulators
# (qemu-aarch64, qemu-arm, qemu-i386, qemu-riscv64) after a harness wipe.
#
# Why this exists, and why the pin is 11.2.0
# ------------------------------------------
# The cross/i686 execution gates run foreign binaries through
# `qemu-<arch>` resolved BY NAME.  An old emulator misjudges modern guest
# code and silently turns "the emulator is stale" into compiler verdicts.
# QEMU upstream ships source, not static user-mode binaries, and Debian sid
# had not yet packaged the 11.2.0 final release when this pin was refreshed
# (it carried 11.1.4 and an 11.2.0~rc2 pre-release).  The harness therefore
# publishes a content-pinned static build assembled from the verified
# upstream source tarball:
#
#   * Source: qemu-11.2.0.tar.xz
#     SHA-256 baae6eac4a6dbeffaff194e23f0fe7f72514480071bb2d0f0e9b70c3b4aaded5
#   * Payload: qemu-user-11.2.0-x86_64.tar.xz on the harness-cache-4
#     release, SHA-256 3b12d9615df02d768c65057c0d4bedc63183634e80faffc6b8af1578d2fb7ece
#     carrying usr/bin-equivalent static qemu-{aarch64,arm,i386,riscv64}.
#
# Both the transport bytes and every extracted binary's `--version` banner
# are checked against the pin, so a stale 11.1.3/11.1.4 tree in the prefix
# is replaced rather than vouched for by its directory name.
#
# Usage: scripts/ensure_qemu_user.sh [install-prefix] [--print-bin]
#   install-prefix defaults to ${LCCC_QEMU_PREFIX:-$HOME/.cache/lccc/qemu-user-11.2.0};
#   binaries land at <prefix>/bin/qemu-<arch>.  The download cache is
#   ${QEMU_DL_DIR:-$HOME/.cache/dl}, the same channel ensure_gas_247.sh
#   and ensure_arm_a64_xml.sh use: a pre-placed archive there must hash to
#   the same pin before it is adopted.
#
# scripts/ensure_qemu_user.sh --self-test
#   exercises the version probe against fake emulators (11.2.0 accepted;
#   8.2.2, the superseded 11.1.3 pin, lookalikes and a missing arch are all
#   rejected) with no network.
set -euo pipefail

QEMU_VERSION=11.2.0
QEMU_ASSET="qemu-user-${QEMU_VERSION}-x86_64.tar.xz"
QEMU_ROOT="qemu-user-${QEMU_VERSION}-x86_64"
QEMU_SHA256=3b12d9615df02d768c65057c0d4bedc63183634e80faffc6b8af1578d2fb7ece
QEMU_URLS=(
    "https://github.com/ms178/lccc/releases/download/harness-cache-4/$QEMU_ASSET"
)
ARCHES=(aarch64 arm i386 riscv64)

print_bin=0
prefix=
self_test=0
for arg in "$@"; do
    case $arg in
        --print-bin) print_bin=1 ;;
        --self-test) self_test=1 ;;
        -h|--help) sed -n '2,38p' "$0"; exit 0 ;;
        --*) echo "ensure_qemu_user: unknown argument: $arg" >&2; exit 2 ;;
        *) [ -z "$prefix" ] || { echo "ensure_qemu_user: only one prefix may be given" >&2; exit 2; }
           prefix=$arg ;;
    esac
done
prefix=${prefix:-${LCCC_QEMU_PREFIX:-$HOME/.cache/lccc/qemu-user-$QEMU_VERSION}}
dl_dir=${QEMU_DL_DIR:-$HOME/.cache/dl}
tarball=$dl_dir/$QEMU_ASSET
bindir=$prefix/bin

_sha256_is() {  # _sha256_is <file> <expected-hex>: whole-digest equality
    local got
    got=$(sha256sum "$1" 2>/dev/null | awk '{print $1}') || return 1
    [[ $got == "$2" ]]
}

# _version_ok <bin-dir>: every required emulator exists and its first
# `--version` line carries the pinned version as a whole token.
# "qemu-i386 version 11.2.0 (static)" is accepted; 8.2.2, 11.1.3,
# 11.2.20 and a missing arch are not.
_version_ok() {
    local dir=$1 arch line
    for arch in "${ARCHES[@]}"; do
        [ -x "$dir/qemu-$arch" ] || return 1
        line=$("$dir/qemu-$arch" --version 2>/dev/null | head -n 1) || return 1
        case $line in
            *" version $QEMU_VERSION "*|*" version $QEMU_VERSION") ;;
            *) return 1 ;;
        esac
    done
}

run_self_test() {
    local td fake
    td=$(mktemp -d)
    # Expand now: at EXIT time the function's locals are out of scope
    # and `set -u` would abort the cleanup with an unbound variable.
    trap "rm -rf '$td'" EXIT
    mkdir -p "$td/good" "$td/old" "$td/lookalike" "$td/missing" "$td/superseded"
    _mk() {  # _mk <dir> <banner-version>
        local d=$1 v=$2 a
        for a in "${ARCHES[@]}"; do
            printf '#!/bin/sh\nprintf "qemu-%s version %s (fake)\\n" "%s" "%s"\n' "$a" "$v" "$a" "$v" > "$d/qemu-$a"
            chmod +x "$d/qemu-$a"
        done
    }
    _mk "$td/good" "$QEMU_VERSION"
    _mk "$td/old" "8.2.2"
    _mk "$td/lookalike" "11.2.20"
    _mk "$td/superseded" "11.1.3"
    _mk "$td/missing" "$QEMU_VERSION"; rm "$td/missing/qemu-arm"
    _version_ok "$td/good"      || { echo "self-test FAIL: $QEMU_VERSION set rejected"; exit 1; }
    ! _version_ok "$td/old"      || { echo "self-test FAIL: 8.2.2 set accepted"; exit 1; }
    ! _version_ok "$td/lookalike" || { echo "self-test FAIL: 11.2.20 lookalike accepted"; exit 1; }
    ! _version_ok "$td/superseded" || { echo "self-test FAIL: superseded 11.1.3 set accepted"; exit 1; }
    ! _version_ok "$td/missing"  || { echo "self-test FAIL: incomplete set accepted"; exit 1; }
    echo "ensure_qemu_user self-test: PASS (accept $QEMU_VERSION; reject 8.2.2, superseded 11.1.3, 11.2.20, incomplete)"
}

if [ "$self_test" = 1 ]; then
    run_self_test
    exit 0
fi

# Fast path: a warm install whose every binary still reports the pin.
if _version_ok "$bindir"; then
    echo "qemu-user: $bindir present (QEMU $QEMU_VERSION, fast path)"
    [ "$print_bin" = 1 ] && echo "$bindir"
    exit 0
fi

for tool in curl sha256sum tar xz; do
    command -v "$tool" >/dev/null 2>&1 || { echo "ensure_qemu_user: $tool is required" >&2; exit 2; }
done

# Download (or adopt a pre-placed archive) and verify the pin before any
# extraction.  The release asset is content-pinned by SHA-256.
mkdir -p "$dl_dir"
if ! _sha256_is "$tarball" "$QEMU_SHA256"; then
    fetched=0
    for url in "${QEMU_URLS[@]}"; do
        echo "qemu-user: fetching $url" >&2
        if curl -fsSL --retry 3 --retry-delay 2 -o "$tarball.part" "$url" \
           && _sha256_is "$tarball.part" "$QEMU_SHA256"; then
            mv "$tarball.part" "$tarball"
            fetched=1
            break
        fi
        rm -f "$tarball.part"
    done
    [ "$fetched" = 1 ] || {
        echo "qemu-user: FATAL: no transport delivered bytes matching the pinned SHA-256 ($QEMU_SHA256)" >&2
        exit 1
    }
fi

# Extract into staging, validate, THEN publish: an interrupted run
# must not leave a half-set that the fast path could accept, and a
# stale previous install is replaced only by a verified new one.
staging=$prefix/.staging.$$
rm -rf "$staging"
mkdir -p "$staging/extract" "$staging/bin"
trap 'rm -rf "$staging"' EXIT
tar -xJf "$tarball" -C "$staging/extract" "$QEMU_ROOT/bin"
for arch in "${ARCHES[@]}"; do
    src="$staging/extract/$QEMU_ROOT/bin/qemu-$arch"
    [ -x "$src" ] || {
        echo "qemu-user: FATAL: $QEMU_ASSET contains no $QEMU_ROOT/bin/qemu-$arch" >&2; exit 1; }
    install -m755 "$src" "$staging/bin/qemu-$arch"
done
_version_ok "$staging/bin" || {
    echo "qemu-user: FATAL: extracted emulators do not all report $QEMU_VERSION" >&2; exit 1; }

mkdir -p "$prefix"
rm -rf "$bindir"
mv "$staging/bin" "$bindir"
printf '%s  %s (QEMU %s static user-mode build)\n' "$QEMU_SHA256" "$QEMU_ASSET" "$QEMU_VERSION" \
    > "$prefix/.lccc-qemu-pin"
rm -rf "$staging"
trap - EXIT

_version_ok "$bindir" || { echo "qemu-user: FATAL: post-install version check failed" >&2; exit 1; }
echo "qemu-user: installed $bindir (QEMU $QEMU_VERSION)"
for arch in "${ARCHES[@]}"; do
    "$bindir/qemu-$arch" --version | head -n 1
done
if [ "$print_bin" = 1 ]; then echo "$bindir"; fi
exit 0
