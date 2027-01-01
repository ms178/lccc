#!/usr/bin/env bash
# ============================================================================
# ensure_qemu_system.sh — provision the pinned qemu-system-x86_64 (11.2.0)
#
# Why this exists, and why it is not in the transport tag hash cache
# ----------------------------------------------------------------
# `qemu_boot_test.sh` boots an LCCC-built bzImage in a system emulator, and the
# version it runs on is part of the result: TCG's instruction decoding, its
# CPU model defaults and its firmware loading all differ between releases.
# Upstream ships source, not static system-emulator binaries, and Debian sid
# carried only 11.1.x when this pin was refreshed.  The harness therefore
# publishes a content-pinned static build assembled from the verified upstream
# source tarball:
#
#   * Source: qemu-11.2.0.tar.xz
#     SHA-256 baae6eac4a6dbeffaff194e23f0fe7f72514480071bb2d0f0e9b70c3b4aaded5
#   * Payload: qemu-system-11.2.0-x86_64.tar.xz on the harness-cache-4 release,
#     SHA-256 f27d94c78e3c7ef21180f8eda2d89a603a9ece093e3e0e3a339a324859db1e1d
#     carrying a static-pie `bin/qemu-system-x86_64` (configured with
#     --target-list=x86_64-softmmu --disable-*) and firmware under share/qemu.
#
# Layout (all under the prefix):
#   bin/qemu-system-x86_64   static emulator (no loader/glibc bootstrap needed)
#   share/qemu/              firmware directory: bios-256k.bin,
#                            linuxboot_dma.bin, kvmvapic.bin, efi-e1000.rom,
#                            vgabios-stdvga.bin and the rest of pc-bios
#   share/seabios -> qemu    compatibility directory for harnesses that take
#                            a separate BIOS directory
#   PIN                      content provenance stamp
#
# Acceptance checks the first `--version` line carries the pinned version as
# a whole token, `-machine help` lists `pc`, `-cpu help` offers `qemu64`, and
# all five firmware files live in the single self-contained `share/qemu`
# directory.  A warm prefix failing any check is rejected rather than reused.
#
# Usage:
#   ensure_qemu_system.sh [PREFIX] [--print-bin] [--print-env] [--self-test]
#
#   PREFIX          install location; defaults to
#                   ${LCCC_QEMU_SYSTEM_PREFIX:-$HOME/.cache/lccc/qemu-system-11.2.0}
#   --print-bin     print the emulator path and nothing else (for `QEMU=$(…)`)
#   --print-env     print `export` lines for QEMU and the firmware directories,
#                   for `eval "$(… --print-env)"`
#   --self-test     run the internal checks against temporary fake prefixes
#
# Environment:
#   QEMU_DL_DIR     tarball cache (default $HOME/.cache/dl), shared with
#                   ensure_qemu_user.sh: a pre-placed archive there must hash
#                   to the pin before it is adopted.
#
# Point the boot test at the result with either of:
#   QEMU=$(scripts/ensure_qemu_system.sh --print-bin) scripts/qemu_boot_test.sh
#   eval "$(scripts/ensure_qemu_system.sh --print-env)"  # QEMU + firmware dirs
# ============================================================================
set -euo pipefail

QEMU_VERSION=11.2.0
QEMU_ASSET="qemu-system-${QEMU_VERSION}-x86_64.tar.xz"
QEMU_ROOT="qemu-system-${QEMU_VERSION}-x86_64"
QEMU_SHA256=f27d94c78e3c7ef21180f8eda2d89a603a9ece093e3e0e3a339a324859db1e1d
QEMU_URLS=(
    "https://github.com/ms178/lccc/releases/download/harness-cache-4/$QEMU_ASSET"
)
# Files a QEMU firmware directory must hold for these harnesses.
# vgabios-stdvga.bin belongs to the contract because `-machine pc` defaults to
# `-vga std` and resolves that ROM from the -L directory the harnesses pass,
# which replaces the compiled-in data dir. See scripts/qemu_firmware.sh.
FIRMWARE=(bios-256k.bin linuxboot_dma.bin kvmvapic.bin efi-e1000.rom vgabios-stdvga.bin)

print_bin=0
print_env=0
self_test=0
prefix=
for arg in "$@"; do
    case $arg in
        --print-bin) print_bin=1 ;;
        --print-env) print_env=1 ;;
        --self-test) self_test=1 ;;
        -h|--help) sed -n '3,/^# ====/p' "$0" | sed '$d'; exit 0 ;;
        --*) echo "ensure_qemu_system: unknown argument: $arg" >&2; exit 2 ;;
        *) [ -z "$prefix" ] || { echo "ensure_qemu_system: only one prefix may be given" >&2; exit 2; }
           prefix=$arg ;;
    esac
done
prefix=${prefix:-${LCCC_QEMU_SYSTEM_PREFIX:-$HOME/.cache/lccc/qemu-system-$QEMU_VERSION}}
dl_dir=${QEMU_DL_DIR:-$HOME/.cache/dl}
if ((print_bin && print_env)); then
    echo 'ensure_qemu_system: choose either --print-bin or --print-env' >&2
    exit 2
fi

_sha256_is() {  # _sha256_is <file> <expected-hex>: whole-digest equality
    local got
    got=$(sha256sum "$1" 2>/dev/null | awk '{print $1}') || return 1
    [[ $got == "$2" ]]
}

# _firmware_ok <prefix>: every required firmware file is present in ONE
# self-contained directory, `share/qemu`.
_firmware_ok() {
    local p=$1 f
    for f in "${FIRMWARE[@]}"; do
        [[ -f $p/share/qemu/$f ]] || return 1
    done
    return 0
}

# _version_ok <prefix>: the acceptance rule for an installed prefix. All three
# parts must hold, because each catches a different failure:
#   1. the emulator runs and reports the pinned version as a WHOLE token on its
#      first --version line — rejects the host's older emulator and lookalikes;
#   2. -machine help lists `pc` and -cpu help offers `qemu64` — proves the
#      binary really initializes and offers the machine/CPU the boot test uses;
#   3. the five required firmware files live in one directory.
_version_ok() {
    local p=$1 banner line
    [ -x "$p/bin/qemu-system-x86_64" ] || return 1
    banner=$(timeout 120 "$p/bin/qemu-system-x86_64" --version 2>/dev/null) || return 1
    line=${banner%%$'\n'*}
    case $line in
        *" version $QEMU_VERSION "*|*" version $QEMU_VERSION") ;;
        *) return 1 ;;
    esac
    # Consume all output: grep -q can SIGPIPE QEMU under pipefail, making
    # a valid installation appear broken when the help exceeds a pipe buffer.
    timeout 120 "$p/bin/qemu-system-x86_64" -machine help 2>/dev/null \
        | grep -E '^[[:space:]]*pc([[:space:]]|$)' >/dev/null || return 1
    timeout 120 "$p/bin/qemu-system-x86_64" -cpu help 2>/dev/null \
        | grep -w 'qemu64' >/dev/null || return 1
    _firmware_ok "$p"
}

# ---- self-test: the acceptance rules, exercised without a download -----------
if [[ $self_test == 1 ]]; then
    for tool in sha256sum timeout; do
        command -v "$tool" >/dev/null 2>&1 || { echo "self-test: $tool missing" >&2; exit 1; }
    done
    td=$(mktemp -d)
    trap 'rm -rf "$td"' EXIT
    for d in good oldver lookalike nofw splitfw noboot missing; do
        mkdir -p "$td/$d/bin" "$td/$d/share/qemu" "$td/$d/share/seabios"
    done
    _mk() {  # _mk <dir> <banner-version>
        cat > "$1/bin/qemu-system-x86_64" <<FAKE
#!/bin/sh
case "\$1" in
    --version) printf 'QEMU emulator version $2\n' ;;
    -machine)  printf 'Supported machines are:\npc                   Standard PC (i440FX + PIIX, 1996) (alias of pc-i440fx-11.2)\n' ;;
    -cpu)      printf 'Available CPUs:\nqemu64               (alias configured by machine type)\n' ;;
esac
FAKE
        chmod +x "$1/bin/qemu-system-x86_64"
    }
    _mk "$td/good"      "$QEMU_VERSION"
    _mk "$td/oldver"    "10.0.13"
    _mk "$td/lookalike" "11.2.20"
    _mk "$td/nofw"      "$QEMU_VERSION"
    _mk "$td/splitfw"   "$QEMU_VERSION"
    # A fake that answers --version correctly but cannot list machines: proves
    # the acceptance rule really starts/initializes the emulator.
    cat > "$td/noboot/bin/qemu-system-x86_64" <<FAKE
#!/bin/sh
case "\$1" in
    --version) printf 'QEMU emulator version $QEMU_VERSION\n' ;;
    *) echo "exec: no such file or directory" >&2; exit 127 ;;
esac
FAKE
    chmod +x "$td/noboot/bin/qemu-system-x86_64"
    for d in good oldver lookalike noboot splitfw; do
        for f in "${FIRMWARE[@]}"; do : > "$td/$d/share/qemu/$f"; done
    done
    rm -f "$td/splitfw/share/qemu/bios-256k.bin"
    : > "$td/splitfw/share/seabios/bios-256k.bin"
    _version_ok "$td/good"      || { echo "self-test FAIL: pinned prefix rejected" >&2; exit 1; }
    _version_ok "$td/oldver"    && { echo "self-test FAIL: 10.0.13 accepted" >&2; exit 1; }
    _version_ok "$td/lookalike" && { echo "self-test FAIL: 11.2.20 accepted" >&2; exit 1; }
    _version_ok "$td/nofw"      && { echo "self-test FAIL: incomplete firmware accepted" >&2; exit 1; }
    _version_ok "$td/splitfw"   && { echo "self-test FAIL: split firmware layout accepted" >&2; exit 1; }
    _version_ok "$td/noboot"    && { echo "self-test FAIL: non-booting emulator accepted" >&2; exit 1; }
    _version_ok "$td/missing"   && { echo "self-test FAIL: absent prefix accepted" >&2; exit 1; }
    echo "ensure_qemu_system: self-test PASS (version + bootability + firmware rules)"
    exit 0
fi

# Publish shell-quoted assignments and nothing else on stdout in either
# machine-readable mode, including on a cold install.
report() {
    if ((print_bin)); then
        printf '%s\n' "$binary"
    elif ((print_env)); then
        printf 'export QEMU=%q\n' "$binary"
        printf 'export QEMU_DATA_DIR=%q\n' "$prefix/share/qemu"
        printf 'export QEMU_ROM_DIR=%q\n' "$prefix/share/qemu"
        printf 'export QEMU_BIOS_DIR=%q\n' "$prefix/share/seabios"
    else
        printf 'ensure_qemu_system: qemu-system-x86_64 %s at %s\n  QEMU=%s\n' \
            "$QEMU_VERSION" "$prefix" "$binary"
    fi
}

# Resolve the parent, not the final path component. Refuse symlink prefixes
# and never delete or replace a nonempty directory on a failed version check.
leaf=$(basename -- "$prefix")
case $leaf in
    /|.|..) echo "ensure_qemu_system: expected a dedicated install directory: $prefix" >&2; exit 2 ;;
esac
parent=$(realpath -m -- "$(dirname -- "$prefix")")
prefix=${parent%/}/$leaf
binary=$prefix/bin/qemu-system-x86_64
if [[ -L $prefix || (-e $prefix && ! -d $prefix) ]]; then
    echo "ensure_qemu_system: not a regular install directory: $prefix" >&2
    exit 2
fi
if _version_ok "$prefix"; then
    report
    exit 0
fi
if [[ -d $prefix ]]; then
    entry=$(find "$prefix" -mindepth 1 -maxdepth 1 -print -quit)
    if [[ -n $entry ]]; then
        echo "ensure_qemu_system: refusing to replace nonempty prefix $prefix; choose a fresh directory" >&2
        exit 2
    fi
fi

for tool in curl sha256sum tar xz timeout; do
    command -v "$tool" >/dev/null 2>&1 || { echo "ensure_qemu_system: $tool is required" >&2; exit 2; }
done
mkdir -p -- "$dl_dir" "$parent"
tarball=$dl_dir/$QEMU_ASSET

# Download (or adopt a pre-placed archive) and verify the pin before any
# extraction.  The release asset is content-pinned by SHA-256.
if ! _sha256_is "$tarball" "$QEMU_SHA256"; then
    fetched=0
    for url in "${QEMU_URLS[@]}"; do
        echo "ensure_qemu_system: fetching $url" >&2
        if curl -fsSL --retry 3 --retry-delay 2 -o "$tarball.part" "$url" \
           && _sha256_is "$tarball.part" "$QEMU_SHA256"; then
            mv -f -- "$tarball.part" "$tarball"
            fetched=1
            break
        fi
        rm -f -- "$tarball.part"
    done
    [ "$fetched" = 1 ] || {
        echo "ensure_qemu_system: FATAL: no transport delivered bytes matching the pinned SHA-256 ($QEMU_SHA256)" >&2
        exit 1
    }
fi

# Keep staging beside its destination so the final publication is a rename,
# not an observable cross-filesystem copy.  Extract, validate, THEN publish:
# an interrupted run cannot leave a half-tree the fast path would accept.
staging=$(mktemp -d -- "$parent/.qemu-system.XXXXXX")
trap 'rm -rf -- "$staging"' EXIT
mkdir -p "$staging/extract" "$staging/prefix"
tar -xJf "$tarball" -C "$staging/extract" "$QEMU_ROOT"
if [[ ! -x "$staging/extract/$QEMU_ROOT/bin/qemu-system-x86_64" ]]; then
    echo "ensure_qemu_system: FATAL: $QEMU_ASSET contains no $QEMU_ROOT/bin/qemu-system-x86_64" >&2
    exit 1
fi
cp -a -- "$staging/extract/$QEMU_ROOT/." "$staging/prefix/"
_version_ok "$staging/prefix" || {
    echo "ensure_qemu_system: FATAL: extracted emulator failed acceptance checks" >&2
    exit 1
}

if ! mv -T -- "$staging/prefix" "$prefix"; then
    # A concurrent installer may already have published the same version.
    if [[ -L $prefix ]] || ! _version_ok "$prefix"; then
        echo "ensure_qemu_system: could not publish a usable prefix at $prefix" >&2
        exit 1
    fi
fi
_version_ok "$prefix" || {
    echo "ensure_qemu_system: the installed prefix at $prefix is not usable" >&2; exit 1;
}
rm -rf -- "$staging"
trap - EXIT
report
