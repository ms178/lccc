#!/usr/bin/env bash
# Build/restore the comparison linkers used by tests/linker/run_linker_tests.py
# and the differential/ICF tooling.
#
# Pinning policy (user directive, refreshed 2026-10-27): the oracles are
#   * GNU ld (bfd) from binutils 2.47  (release tarball, ftp.gnu.org)
#   * mold 3.0.0                       (release tarball, github.com/rui314/mold),
#                                      built with Cargo target features
#                                      x86_64,i386 only (see below)
#   * LLVM lld 23.1.x                  (apt.llvm.org llvm-toolchain-<codename>-23;
#                                      the installed version is asserted to be
#                                      23.1.* and recorded in ORACLES.lock)
#   * wild at git HEAD                 (clone of github.com/davidlattimore/wild;
#                                      skip with WITH_WILD=0)
# The distro-default ld is NOT an oracle: two false "lccc is broken" verdicts
# earlier in this series came from stale oracle revisions, and an oracle you
# cannot date is not an oracle.
#
# $ARTIFACTS/ORACLES.lock is a GENERATED INVENTORY, not an input: every run
# rewrites it (atomically) with the exact `--version` banners of the oracles
# that run resolved and exposed, and nothing reads it back — the pins are the
# variables below.  It lists exactly the oracles that have wrappers in
# $LINKDIR after the run.
#
# WITH_WILD=0 contract: wild is not part of the oracle set for this run — no
# build, no `wild` wrapper (a stale one from an earlier WITH_WILD=1 run is
# removed) and no inventory entry.  A previously built binary stays in
# $ARTIFACTS so that a later WITH_WILD=1 run restores it without rebuilding.
# Wrappers whose target is missing are likewise removed, never left dangling.
#
# Build-time preset (2-vCPU / 2 GB host, -j2 research policy):
#   * mold: mold 3.x is a Rust program; the CMake build and its
#     `-DMOLD_TARGETS=` preset were removed upstream.  The equivalent
#     x86-only preset is Cargo's per-target feature set in cli/Cargo.toml:
#     `cargo build --release -p mold-cli --no-default-features
#      --features x86_64,i386,system-allocator`. Each target is a separate crate, so
#     restricting it to the two x86 ELF targets drops the other eighteen
#     target crates from the build.  Then ./install-mold.sh installs bin/
#     plus lib/mold/mold-wrapper.so and the libexec/mold/ld sibling.
#   * binutils: the pinned 2.47 program set is restored as a verified binary
#     from the GitHub-only agent cache (no per-run configure/make).
#   * lld: a source build of LLVM is hours on this host; the apt.llvm.org
#     release build of the same 23.1 branch is used instead.
#
# Storage layout:
#   * installed oracle binaries -> $ARTIFACTS (default $HOME/artifacts/oracles);
#   * tarballs + build trees     -> $SRC (default $HOME/.cache/lccc-oracle-src),
#     deleted after a successful install — a binutils build tree alone is
#     several hundred MB;
#   * optional install cache     -> $ORACLE_CACHE (unset: disabled).  For
#     hosts whose persistence keeps plain files but drops executables (some
#     sandboxed workspaces): each fresh install is also archived there as a
#     .tar.xz, and a missing executable is re-extracted before anything is
#     rebuilt (bfd ~15 min, mold ~40 min at -j2).  Off by default because
#     on an ordinary machine it only doubles the disk use;
#   * lld lives in /usr (apt) and is re-installed after a wipe (~30 s).
#
# Idempotent: re-running verifies and skips whatever already checks out.
set -euo pipefail
REPO=$(CDPATH= cd -- "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)

# Apply the same version proof to freshly built AND restored executables.
# A stale binary in a directory named bfd-2.47 must never be published as 2.47.
# shellcheck source=oracle_versions.sh
source "$(dirname "${BASH_SOURCE[0]}")/oracle_versions.sh"
# shellcheck source=native_bfd_wrapper.sh
source "$(dirname "${BASH_SOURCE[0]}")/native_bfd_wrapper.sh"

JOBS="${JOBS:-2}"                      # research policy: -j2
ARTIFACTS="${ARTIFACTS:-$HOME/artifacts/oracles}"
PREFIX="${PREFIX:-$ARTIFACTS}"         # install root == persistent root
SRC="${SRC:-$HOME/.cache/lccc-oracle-src}"
LINKDIR="${LINKDIR:-$HOME/artifacts/bin}"
CACHE="${ORACLE_CACHE:-}"              # optional install cache (see above)

BINUTILS_VER=2.47
# Same release bytes as scripts/ensure_gas_247.sh. This archive stamps its
# binaries 2.47.20260726; oracle_versions.sh accepts that exact banner.
BINUTILS_SHA256=154ab23b60070e8f27013c22977f1129425d67d1e8acd6e13010e617811e4cff
MOLD_VER=3.0.0
# Upstream v3.0.0 cli/Cargo.toml: `system-allocator` is a real, non-default
# feature (mimalloc is an unconditional git dependency otherwise).  The
# research preset is x86 targets + the system allocator, matching
# tests/linker/setup_oracles.sh so both produce the SAME source oracle.
MOLD_FEATURES='x86_64,i386,system-allocator'
# cache  = hash-verified upstream release bytes from the agent tag cache
#          (same digest CI pins), functionally probed for elf_i386 and
#          elf_x86_64; seconds instead of a ~40-minute source build.
# source = the -C target-cpu=native, system-allocator research build,
#          required when the oracle is used for LINK TIMING.
MOLD_PREFER="${MOLD_PREFER:-cache}"
case $MOLD_PREFER in
    cache|source) ;;
    *) printf 'invalid MOLD_PREFER: %s (expected cache or source)\n' "$MOLD_PREFER" >&2; exit 2 ;;
esac
# The mode is part of the install/archive key. A warm functional-test cache
# must never satisfy an explicitly requested native timing build.
mold_cache="mold-$MOLD_VER-release"
mold_source="mold-$MOLD_VER-x86-native"
LLD_MAJOR=23
LLD_MINOR_PIN=23.1
WITH_WILD="${WITH_WILD:-1}"
WILD_REPO=https://github.com/davidlattimore/wild.git
LOCK="$ARTIFACTS/ORACLES.lock"

mkdir -p "$PREFIX" "$SRC" "$LINKDIR"

note() { printf '%s\n' "$*"; }

# Fail in seconds, not after a 15-minute binutils build, when a tool a later
# step needs is missing (a fresh container has no cmake, so mold used to die
# with exit 127 only after bfd had been built).
need() {
    local t missing=()
    for t in "$@"; do command -v "$t" >/dev/null 2>&1 || missing+=("$t"); done
    [ ${#missing[@]} -eq 0 ] && return 0
    note "setup_oracles: missing required tool(s): ${missing[*]}"
    note "  e.g. sudo apt-get install -y build-essential cmake xz-utils curl git"
    exit 1
}

# Optional install cache ($ORACLE_CACHE; see "Storage layout").  Both
# helpers are no-ops without it.
restore_cached() {  # <prefix dir> <executable path inside it>
    [ -x "$PREFIX/$1/$2" ] && return 0
    [ -n "$CACHE" ] && [ -f "$CACHE/$1.tar.xz" ] || return 1
    tar -xJf "$CACHE/$1.tar.xz" -C "$PREFIX" && [ -x "$PREFIX/$1/$2" ]
}
cache_prefix() {    # <prefix dir>
    [ -n "$CACHE" ] || return 0
    mkdir -p "$CACHE"
    tar -cJf "$CACHE/$1.tar.xz.tmp" -C "$PREFIX" "$1"
    mv -f "$CACHE/$1.tar.xz.tmp" "$CACHE/$1.tar.xz"
}

need_cargo() {
    # A caller may have selected a pinned toolchain on PATH. The usual
    # rustup directory is a fallback, not a reason to override that choice.
    if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
        PATH="$PATH:$HOME/.cargo/bin"
    fi
    need cargo
}

need curl tar xz sha256sum git python3
restore_cached "bfd-$BINUTILS_VER" bin/ld || need git python3
# cargo/cc are only needed on source builds, not for a verified cache hit.
if [ "$WITH_WILD" = 1 ]; then
    restore_cached wild-git bin/wild || need_cargo
fi

# ── GNU ld 2.47 (primary oracle) ────────────────────────────────────────────

# Match the native driver/runtime layout, not the cached binary's upstream
# configure defaults (which omit Debian multiarch libc and default to old
# dtags). The stable ld-2.47 wrapper below supplies these defaults while
# preserving caller overrides; version equality alone is not a usable oracle.
native_multiarch=$(gcc -print-multiarch)
native_lib_path=/usr/local/lib:/lib:/usr/lib:/lib64:/usr/lib64
if [ -n "$native_multiarch" ] && [ -d "/lib/$native_multiarch" ]; then
    native_lib_path="/usr/local/lib/$native_multiarch:/lib/$native_multiarch:/usr/lib/$native_multiarch:$native_lib_path"
fi
# The native x86 linker also serves direct elf_i386 links without a GCC
# driver supplying -L. Include installed multilib roots in its search policy.
for libdir in /lib32 /usr/lib32 /lib/i386-linux-gnu /usr/lib/i386-linux-gnu; do
    [ ! -d "$libdir" ] || native_lib_path="$native_lib_path:$libdir"
done
bfd_layout="native-wrapper-v1;new-dtags=1;sysroot=/;lib-path=$native_lib_path"
bfd_layout_stamp="$PREFIX/bfd-$BINUTILS_VER/.native-layout"
if [ -x "$PREFIX/bfd-$BINUTILS_VER/bin/ld" ] &&
   oracle_native_layout_matches "$bfd_layout_stamp" "$bfd_layout"; then
    note "ld    : $("$PREFIX/bfd-$BINUTILS_VER/bin/ld" --version | head -1) (restored from $ARTIFACTS)"
else
    # The reviewed GitHub-only agent cache ships a bookworm-compatible 2.47
    # binary set, so every consumer gets bytes instead of a 10-15 minute
    # source build on each fresh runner.
    bash "$REPO/scripts/ensure_binutils_247_binary.sh" --prefix "$PREFIX/bfd-$BINUTILS_VER"
    printf '%s\n' "$bfd_layout" > "$bfd_layout_stamp"
    cache_prefix "bfd-$BINUTILS_VER"
    note "ld    : $("$PREFIX/bfd-$BINUTILS_VER/bin/ld" --version | head -1) (verified binary)"
fi

oracle_require_version "$PREFIX/bfd-$BINUTILS_VER/bin/ld" "$BINUTILS_VER"

# ── mold 3.0.0 ──────────────────────────────────────────────────────────────
if [[ "$MOLD_PREFER" == cache ]] &&
   { { restore_cached "$mold_cache" bin/mold && oracle_mold_release_matches "$PREFIX/$mold_cache/bin/mold"; } ||
     { PATH="$PREFIX/bfd-$BINUTILS_VER/bin:$PATH" \
         bash "$REPO/scripts/ensure_mold_300_binary.sh" --prefix "$PREFIX/$mold_cache" &&
       oracle_mold_release_matches "$PREFIX/$mold_cache/bin/mold"; }; }; then
    mold_install=$mold_cache
    mold_build_receipt="digest-pinned release cache v$MOLD_VER (x86 ELF targets probed on install)"
else
    mold_install=$mold_source
    mold_mode_receipt="features=$MOLD_FEATURES; target-cpu=native"
    if ! restore_cached "$mold_install" bin/mold; then
        TARBALL="$SRC/mold-$MOLD_VER.tar.gz"
        [ -f "$TARBALL" ] || { note "mold  : fetching mold $MOLD_VER"; \
            curl -fsSL -o "$TARBALL" "https://github.com/rui314/mold/archive/refs/tags/v$MOLD_VER.tar.gz"; }
        MT="$SRC/mold-$MOLD_VER"
        rm -rf "$MT"; tar -xzf "$TARBALL" -C "$SRC"
        if [ -f "$MT/CMakeLists.txt" ] && [ ! -f "$MT/Cargo.toml" ]; then
            need cmake cc c++
            ( cd "$MT"
              cmake -S . -B build \
                    -DCMAKE_BUILD_TYPE=Release \
                    -DMOLD_TARGETS="X86_64;I386" \
                    -DMOLD_USE_MIMALLOC=OFF \
                    -DCMAKE_INSTALL_PREFIX="$PREFIX/$mold_install"
              cmake --build build -j "$JOBS"
              cmake --install build
              strip "$PREFIX/$mold_install/bin/mold" 2>/dev/null || true )
            mold_mode_receipt="cmake MOLD_TARGETS=X86_64;I386; MOLD_USE_MIMALLOC=OFF"
        else
            need_cargo
            need cc
            ( cd "$MT"
              RUSTFLAGS='-C target-cpu=native' \
              cargo build --release --locked -j "$JOBS" -p mold-cli \
                    --no-default-features --features "$MOLD_FEATURES"
              PREFIX="$PREFIX/$mold_install" ./install-mold.sh
              strip "$PREFIX/$mold_install/bin/mold" 2>/dev/null || true )
        fi
        rm -rf "$MT"
        oracle_require_version "$PREFIX/$mold_install/bin/mold" "$MOLD_VER"
        cache_prefix "$mold_install"
    fi
    mold_build_receipt="native source v$MOLD_VER; $mold_mode_receipt"
fi
mold_bin="$PREFIX/$mold_install/bin/mold"
oracle_require_version "$mold_bin" "$MOLD_VER"
note "mold  : $("$mold_bin" --version) ($mold_build_receipt)"

# ── LLVM lld 23.1.x (pre-installed / rootless slice / apt.llvm.org) ────────
lld_line=${LLD_MINOR_PIN//./\\.}
lld_matches_pin() {
    local cand=$1 b
    [ -n "$cand" ] && [ -x "$cand" ] || return 1
    b=$("$cand" --version 2>/dev/null | head -1) || return 1
    [[ $b =~ ^((Debian|Ubuntu)[[:blank:]]+)?LLD[[:blank:]]+$lld_line\.[0-9]+($|[[:space:]]) ]]
}

if [[ -n ${LLD_BIN:-} && ( $LLD_BIN != /* || ! -x $LLD_BIN ) ]]; then
    note "lld   : LLD_BIN must be an absolute executable path ($LLD_BIN)"
    exit 1
fi
if [[ -z ${LLD_BIN:-} ]]; then
    for cand in \
        "/usr/bin/ld.lld-$LLD_MAJOR" \
        "$(command -v "ld.lld-$LLD_MAJOR" 2>/dev/null || true)" \
        "$(command -v ld.lld 2>/dev/null || true)" \
        "$HOME/.cache/lccc/agent-toolchains/bin/ld.lld" \
        /var/tmp/llvm-"$LLD_MINOR_PIN"*/bin/ld.lld; do
        if lld_matches_pin "$cand"; then
            LLD_BIN=$(CDPATH= cd -- "$(dirname "$cand")" && pwd)/$(basename "$cand")
            break
        fi
    done
fi
LLD_BIN=${LLD_BIN:-/usr/bin/ld.lld-$LLD_MAJOR}
if [ ! -x "$LLD_BIN" ]; then
    if [ -f "$REPO/scripts/restore_llvm_oracle_slice.py" ] &&
       { [ "$(id -u)" != 0 ] && ! sudo -n true 2>/dev/null; }; then
        lld_slice="$PREFIX/llvm-${LLD_MINOR_PIN}.6"
        note "lld   : restoring rootless LLVM ${LLD_MINOR_PIN}.6 oracle slice into $lld_slice"
        python3 "$REPO/scripts/restore_llvm_oracle_slice.py" --prefix "$lld_slice"
        LLD_BIN="$lld_slice/bin/ld.lld"
    else
        codename=$( . /etc/os-release && echo "${VERSION_CODENAME:-}" )
        [ -n "$codename" ] || { note "lld   : cannot determine distro codename"; exit 1; }
        note "lld   : installing lld-$LLD_MAJOR from apt.llvm.org ($codename)"
        sudo install -d -m 0755 /etc/apt/keyrings
        curl -fsSL https://apt.llvm.org/llvm-snapshot.gpg.key \
            | sudo tee /etc/apt/keyrings/apt.llvm.org.asc >/dev/null
        echo "deb [signed-by=/etc/apt/keyrings/apt.llvm.org.asc] https://apt.llvm.org/$codename/ llvm-toolchain-$codename-$LLD_MAJOR main" \
            | sudo tee /etc/apt/sources.list.d/llvm-$LLD_MAJOR.list >/dev/null
        sudo apt-get update -qq -o Dir::Etc::sourcelist=sources.list.d/llvm-$LLD_MAJOR.list \
            -o Dir::Etc::sourceparts=- -o APT::Get::List-Cleanup=0 >/dev/null
        sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "lld-$LLD_MAJOR" >/dev/null
    fi
fi
lld_banner=$("$LLD_BIN" --version)
lld_banner=${lld_banner%%$'\n'*}
if [[ ! $lld_banner =~ ^((Debian|Ubuntu)[[:blank:]]+)?LLD[[:blank:]]+$lld_line\.[0-9]+($|[[:space:]]) ]]; then
    note "lld   : version pin violated (want $LLD_MINOR_PIN.*): $lld_banner"
    exit 1
fi
note "lld   : $lld_banner"

# ── wild, git HEAD (Rust; revision stamped in REVISION) ─────────────────────
if [ "$WITH_WILD" != 1 ]; then
    note "wild  : skipped (WITH_WILD=0)"
elif [ -x "$PREFIX/wild-git/bin/wild" ] && [ -f "$PREFIX/wild-git/REVISION" ]; then
    note "wild  : $("$PREFIX/wild-git/bin/wild" --version 2>&1 | head -1) (restored from $ARTIFACTS; rev $(cat "$PREFIX/wild-git/REVISION"))"
else
    need_cargo
    WT="$SRC/wild"
    rm -rf "$WT"; git clone --depth 1 "$WILD_REPO" "$WT"
    ( cd "$WT"
      REV="$(git rev-parse --short HEAD)"
      note "wild  : building HEAD = $REV"
      if grep -q 'name = "wild-linker"' wild/Cargo.toml Cargo.toml 2>/dev/null; then
          RUSTFLAGS='-C target-cpu=native' cargo build --release --locked -j "$JOBS" -p wild-linker --bin wild
      else
          RUSTFLAGS='-C target-cpu=native' cargo build --release --locked -j "$JOBS"
      fi
      mkdir -p "$PREFIX/wild-git/bin" && install -s target/release/wild "$PREFIX/wild-git/bin/wild"
      echo "$REV" > "$PREFIX/wild-git/REVISION" )
    rm -rf "$WT"
    cache_prefix wild-git
    note "wild  : $("$PREFIX/wild-git/bin/wild" --version 2>&1 | head -1) (built)"
fi

# ── convenience wrappers (stable names on PATH) ─────────────────────────────
# Versioned wrapper names embed their pin: after a mold pin bump the old
# `mold-<oldver>` wrapper would otherwise keep vouching for the stale
# oracle in $LINKDIR forever.  Remove versioned mold wrappers that are
# not the current pin (this directory holds only script-written wrappers).
for stale in "$LINKDIR"/mold-[0-9]*; do
    [ -e "$stale" ] || continue
    [ "$stale" = "$LINKDIR/mold-$MOLD_VER" ] || rm -f "$stale"
done
WILD_BIN="$PREFIX/wild-git/bin/wild"
wild_enabled=0
[ "$WITH_WILD" = 1 ] && [ -x "$WILD_BIN" ] && wild_enabled=1
for pair in "ld-$BINUTILS_VER:$PREFIX/bfd-$BINUTILS_VER/bin/ld" \
            "mold-$MOLD_VER:$mold_bin" \
            "ld.lld-$LLD_MINOR_PIN:$LLD_BIN" \
            "wild:$WILD_BIN"; do
    name="${pair%%:*}"; target="${pair#*:}"
    if [ ! -x "$target" ] || { [ "$name" = wild ] && [ "$wild_enabled" != 1 ]; }; then
        rm -f "$LINKDIR/$name"
        continue
    fi
    if [ "$name" = "ld-$BINUTILS_VER" ]; then
        write_native_bfd_wrapper "$LINKDIR/$name.tmp" "$target" "$native_lib_path"
    else
        printf '#!/bin/bash\nexec %q "$@"\n' "$target" > "$LINKDIR/$name.tmp"
        chmod +x "$LINKDIR/$name.tmp"
    fi
    mv -f "$LINKDIR/$name.tmp" "$LINKDIR/$name"
done

# ── ORACLES.lock: generated inventory of the oracles exposed above ─────────
{
    printf '# %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ) setup_oracles.sh"
    printf 'ld      %s\n' "$("$PREFIX/bfd-$BINUTILS_VER/bin/ld" --version | head -1)"
    printf 'mold    %s (%s)\n' "$("$mold_bin" --version)" "$mold_build_receipt"
    printf 'ld.lld  %s\n' "$lld_banner"
    if [ "$wild_enabled" = 1 ]; then
        printf 'wild    %s (rev %s)\n' "$("$WILD_BIN" --version 2>&1 | head -1)" \
            "$(cat "$PREFIX/wild-git/REVISION" 2>/dev/null || echo unknown)"
    fi
} > "$LOCK.tmp" && mv -f "$LOCK.tmp" "$LOCK"

echo
note "Oracles under $PREFIX (wipe-safe); wrappers in $LINKDIR; banners in $LOCK."
