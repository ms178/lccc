#!/usr/bin/env bash
# Install the Clang oracle the ext_vector_type gates compare against:
# Clang 23.1.7, EXACTLY (tests/regression/lib/clang_oracle.sh states why the
# version is part of the contract). Hosted CI and developers without that
# release on PATH both use this script; it is idempotent and cache-friendly.
#
# Source: the official LLVM release asset for Linux x86-64, pinned by the
# SHA-256 digest GitHub publishes for it. The shared slice includes Clang,
# LLD, resource headers and x86-64 ASan/UBSan. Its reviewed 104-MiB archive
# is cached identically in release assets and the GitHub-only tag.
#
# Usage:
#   scripts/ci_install_clang_oracle.sh [--prefix DIR] [--print-bin]
#
# Exit status 0 means `$PREFIX/bin/clang -dumpversion` prints 23.1.7. Under
# GitHub Actions the script also exports CLANG=<that binary> through
# $GITHUB_ENV so every later step's gate resolves the oracle via $CLANG.
#
# The offline freshness gate checks this identity against the shared slice,
# release lock, tag lock and active consumers. Publication never relabels an
# old payload; the incremental publisher fetches the official archive anew.
set -Eeuo pipefail

VERSION=23.1.7
ASSET="LLVM-$VERSION-Linux-X64.tar.zst"
URL="https://github.com/llvm/llvm-project/releases/download/llvmorg-$VERSION/$ASSET"
# `gh api repos/llvm/llvm-project/releases/tags/llvmorg-23.1.7 --jq
#  '.assets[] | select(.name=="LLVM-23.1.7-Linux-X64.tar.zst") | .digest'`
# (published 2026-12-02; digest and byte size from the release asset metadata)
SHA256=bfee2ae6c504a25959214f4af7bfaa7e29b4aaef54f98f59daa3385449c5baf0

prefix=${LCCC_CLANG_ORACLE_PREFIX:-${XDG_CACHE_HOME:-$HOME/.cache}/lccc/clang-oracle/$VERSION}
print_bin=0
while [ $# -gt 0 ]; do
    case $1 in
        --prefix) prefix=$2; shift 2 ;;
        # Callers may *state* the version they expect; it is verified against
        # the pin rather than honoured, because two installable Clangs would
        # make every "matches the Clang oracle" claim ambiguous. The flag
        # exists so a workflow that names a version fails here, at
        # provisioning, instead of silently installing a different one.
        --version)
            [ "${2:-}" = "$VERSION" ] || {
                echo "ci_install_clang_oracle: --version ${2:-} is not the pinned oracle $VERSION" >&2
                exit 2
            }
            shift 2 ;;
        --print-bin) print_bin=1; shift ;;
        -h|--help) sed -n '2,30p' "$0"; exit 0 ;;
        *) echo "ci_install_clang_oracle: unknown argument: $1" >&2; exit 2 ;;
    esac
done

log() { printf '[clang-oracle] %s\n' "$*" >&2; }

# Every failure is reported as a GitHub annotation when running under
# Actions: the raw job log is not always reachable from a reviewer's seat,
# the check-run API is. `fail` is for conditions this script detects; the
# ERR trap covers a tool exiting non-zero under `set -e`, naming the command,
# its status and the last lines the tools wrote to $errlog.
errlog=
annotate() {
    if [ -n "${GITHUB_ACTIONS:-}" ]; then
        local msg=$*
        msg=${msg//'%'/%25}; msg=${msg//$'\r'/%0D}; msg=${msg//$'\n'/%0A}
        printf '::error title=Clang %s oracle::%s\n' "$VERSION" "$msg"
    fi
}
fail() {
    log "FAIL: $*"
    annotate "$*"
    exit 1
}
on_err() {
    local status=$1 line=$2 cmd=$3 detail=
    [ -n "$errlog" ] && [ -s "$errlog" ] && detail=$'\n'"$(tail -n 20 "$errlog")"
    log "FAIL: line $line: \`$cmd' exited $status$detail"
    annotate "line $line: $cmd exited $status$detail"
    exit "$status"
}
trap 'on_err $? $LINENO "$BASH_COMMAND"' ERR

# The same implementation restores the ABI oracle, research slice and cache
# payload. It hashes every warm-prefix member and probes Clang, LLD, headers,
# ASan and UBSan before reuse; a version banner alone is not an installation.
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
python3 "$root/scripts/restore_llvm_oracle_slice.py" --prefix "$prefix" >&2
ver=$("$prefix/bin/clang" -dumpversion)
[ "$ver" = "$VERSION" ] || fail "$prefix/bin/clang reports $ver, expected $VERSION"
log "Clang $VERSION oracle at $prefix/bin/clang"
if [ -n "${GITHUB_ENV:-}" ]; then
    echo "CLANG=$prefix/bin/clang" >> "$GITHUB_ENV"
fi
if [ "$print_bin" = 1 ]; then
    echo "$prefix/bin/clang"
fi
