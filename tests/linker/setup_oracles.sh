#!/usr/bin/env bash
# ============================================================================
# LCCC linker oracle provisioning
#
# Builds the reference linkers that `run_linker_tests.py`
# and `real_workloads.py` compare against.  Project policy, encoded here so it
# is honoured automatically instead of remembered:
#
#   * mold is pinned to the v3.0.0 release tag by default (research owner's
#     standing preference, refreshed 2026-10-27: latest public release)
#     and wild tracks git HEAD. Mold prefers the digest-pinned release cache
#     for functional tests; MOLD_PREFER=source selects a separate native
#     x86-only build for timings. Other MOLD_REF values require source.
#     MOLD_REF=HEAD --force refreshes an existing HEAD build.
#
#   * lld is pinned to the release/23.x branch (matching the Clang 23.1
#     codegen oracle channel) and built with LLVM_TARGETS_TO_BUILD=X86 only —
#     the same restrict-the-targets trick as mold, applied to LLVM.
#
#   * Build both with `-march=native`: the oracles are timing references, so
#     they must not be handicapped relative to lccc.
#
#   * Restrict mold to the targets we actually compare against.  mold
#     3.x is a Rust program (the CMake build and its -DMOLD_TARGETS=
#     preset are gone): each of its ~20 ELF targets is a separate crate
#     under arch/, selected by a same-named Cargo feature of mold-cli.
#     The x86-only preset is therefore
#         cargo build --release -p mold-cli \
#             --no-default-features --features x86_64,i386,system-allocator
#     Dropping the targets we never test cuts the build to a few
#     minutes on a 2-core box; ./install-mold.sh then installs bin/ +
#     lib/mold/mold-wrapper.so + libexec/mold/ld.
#
#   * Skip work we do not need: mimalloc off (we are not benchmarking mold's
#     allocator against itself), and only the `wild` binary from wild's
#     workspace (not linker-diff, benchmarks, integration tests).
#
# Existing builds are reused within a variant, not across cache/source modes.
#
# Usage:
#   tests/linker/setup_oracles.sh [--force] [--prefix DIR]
#
# Afterwards add "$PREFIX/bin" to PATH.
# ============================================================================
set -euo pipefail
REPO=$(CDPATH= cd -- "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
# shellcheck source=../../tools/linker/oracle_versions.sh
source "$REPO/tools/linker/oracle_versions.sh"

PREFIX=${LCCC_ORACLE_PREFIX:-/home/user/tools}
FORCE=0
JOBS=${JOBS:-2}

# Version pins.  The research owner's standing preference pins mold to
# the latest public release (v3.0.0 since 2026-10-05, refreshed
# 2026-10-27) while wild stays on git HEAD: release-tagged
# oracles give reproducible timing baselines, and a stale *pinned* oracle is
# still auditable because the ref is recorded below.  Override with
#     MOLD_REF=HEAD tests/linker/setup_oracles.sh
# to go back to tracking upstream main (the pre-2026-09-13 policy, kept for
# the false-failure regressions it once protected against).
# A pinned checkout is cloned into its own directory so a HEAD build and a
# pinned build can coexist, and the installed binary is suffixed with the ref.
# The canonical names (mold, wild) always point at the most recently built
# ref so the test suites' `shutil.which` discovery keeps working.
# `--only mold,wild` builds a subset (comma-separated: mold wild bfd lld).
# Default is all four.  Useful on a 2-core box where the bfd/lld source builds
# cost far more than the comparison being run needs.
ONLY=${ONLY:-mold,wild,bfd,lld}
want() { [[ ",$ONLY," == *",$1,"* ]]; }

MOLD_REF=${MOLD_REF:-v3.0.0}
MOLD_PREFER=${MOLD_PREFER:-cache}
MOLD_FEATURES=x86_64,i386,system-allocator
WILD_REF=${WILD_REF:-HEAD}
ref_suffix() { [[ $1 == HEAD ]] && echo "" || echo "-$(echo "$1" | tr '/.' '__')"; }
# Check out a tag/branch/SHA, tolerating the `v` prefix that upstream uses on
# its release tags (mold tags `v3.0.0`, not `3.0.0`).
checkout_ref() {
  local dir=$1 ref=$2
  if [[ $ref == HEAD ]]; then git -C "$dir" reset -q --hard origin/main; return; fi
  git -C "$dir" checkout -q "refs/tags/$ref" 2>/dev/null && return
  git -C "$dir" checkout -q "refs/tags/v$ref" 2>/dev/null && return
  git -C "$dir" checkout -q "$ref" 2>/dev/null && return
  echo "fatal: ref '$ref' not found in $dir" >&2; exit 1
}

while [[ $# -gt 0 ]]; do
  case $1 in
    --force)  FORCE=1; shift ;;
    --only)   ONLY=$2; shift 2 ;;
    --prefix) PREFIX=$2; shift 2 ;;
    -j)       JOBS=$2; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

case $MOLD_PREFER in
  cache|source) ;;
  *) printf 'invalid MOLD_PREFER: %s (expected cache or source)\n' "$MOLD_PREFER" >&2; exit 2 ;;
esac

mkdir -p "$PREFIX"
PREFIX=$(CDPATH= cd -- "$PREFIX" && pwd)
BIN="$PREFIX/bin"
SRC="$PREFIX"
mkdir -p "$BIN"

have() { [[ -x "$BIN/$1" ]] && [[ $FORCE -eq 0 ]]; }

log() { printf '\n=== %s\n' "$*"; }

# --- native flags -----------------------------------------------------------
# -march=native is refused by some cross/QEMU environments; fall back quietly.
NATIVE="-march=native"
if ! echo 'int main(void){return 0;}' | cc -x c -march=native -o /dev/null - 2>/dev/null; then
  echo "note: -march=native unsupported by this compiler, falling back to -O2 only"
  NATIVE=""
fi

# ---------------------------------------------------------------------------
# mold
# ---------------------------------------------------------------------------
verify_mold_version() {
  if [[ $MOLD_REF =~ ^v?([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    oracle_require_version "$1" "${BASH_REMATCH[1]}"
  fi
}

mold_provenance=''
if want mold; then
  MOLD_NAME="mold$(ref_suffix "$MOLD_REF")"
  release="$MOLD_NAME-release"
  if [[ $MOLD_PREFER == cache && ($MOLD_REF == v3.0.0 || $MOLD_REF == 3.0.0) ]] &&
     { { have "$release" && oracle_mold_release_matches "$BIN/$release"; } ||
       { bash "$REPO/scripts/ensure_mold_300_binary.sh" --prefix "$SRC/mold-cache-v3.0.0" &&
         install -m755 "$SRC/mold-cache-v3.0.0/bin/mold" "$BIN/$release" &&
         oracle_mold_release_matches "$BIN/$release"; }; }; then
    mold_selected=$release
    mold_provenance="digest-pinned release cache v3.0.0 (x86 ELF targets probed on install)"
  else
    mold_selected="$MOLD_NAME-x86-native"
    mold_receipt="$BIN/$mold_selected.revision"
    mold_mode_file="$BIN/$mold_selected.mode"
    if ! have "$mold_selected" || [ ! -s "$mold_receipt" ]; then
      MOLD_DIR="$SRC/mold-src$(ref_suffix "$MOLD_REF")"
      if [[ ! -d "$MOLD_DIR/.git" ]]; then
        rm -rf "$MOLD_DIR"
        git clone --filter=blob:none https://github.com/rui314/mold.git "$MOLD_DIR"
      fi
      git -C "$MOLD_DIR" fetch --filter=blob:none origin --tags >/dev/null
      checkout_ref "$MOLD_DIR" "$MOLD_REF"
      mold_revision=$(git -C "$MOLD_DIR" rev-parse HEAD)
      if [[ -f "$MOLD_DIR/CMakeLists.txt" && ! -f "$MOLD_DIR/Cargo.toml" ]]; then
        log "building mold $MOLD_REF (CMake MOLD_TARGETS=X86_64;I386)"
        command -v cmake >/dev/null || { echo "cmake is required for mold 2.x" >&2; exit 1; }
        command -v cc >/dev/null || { echo "cc is required for mold 2.x" >&2; exit 1; }
        ( cd "$MOLD_DIR" && \
          cmake -S . -B build \
                -DCMAKE_BUILD_TYPE=Release \
                -DMOLD_TARGETS="X86_64;I386" \
                -DMOLD_USE_MIMALLOC=OFF \
                -DCMAKE_CXX_FLAGS="-O2 $NATIVE" \
                -DCMAKE_INSTALL_PREFIX="$MOLD_DIR/inst" && \
          cmake --build build -j "$JOBS" && \
          cmake --install build )
        printf '%s\n' "cmake MOLD_TARGETS=X86_64;I386; MOLD_USE_MIMALLOC=OFF" > "$mold_mode_file"
      else
        log "building mold $MOLD_REF (cargo features: $MOLD_FEATURES)"
        command -v cargo >/dev/null || { echo "cargo is required for mold 3.x" >&2; exit 1; }
        command -v cc >/dev/null || { echo "cc is required to build mold-wrapper.so" >&2; exit 1; }
        ( cd "$MOLD_DIR" && \
          RUSTFLAGS="-C target-cpu=native" \
          cargo build --release --locked -j "$JOBS" -p mold-cli \
                --no-default-features --features "$MOLD_FEATURES" && \
          PREFIX="$MOLD_DIR/inst" ./install-mold.sh )
        printf '%s\n' "features=$MOLD_FEATURES; target-cpu=native" > "$mold_mode_file"
      fi
      verify_mold_version "$MOLD_DIR/inst/bin/mold"
      install -m755 "$MOLD_DIR/inst/bin/mold" "$BIN/$mold_selected"
      printf '%s\n' "$mold_revision" > "$mold_receipt"
    fi
    mold_mode_text=$(cat "$mold_mode_file" 2>/dev/null || echo "features=$MOLD_FEATURES; target-cpu=native")
    mold_provenance="source $(cat "$mold_receipt"); $mold_mode_text"
  fi
  verify_mold_version "$BIN/$mold_selected"
  mold_banner=$("$BIN/$mold_selected" --version)
  mold_banner=${mold_banner%%$'\n'*}
  # A warm cache/source switch must repoint the public aliases, too.
  ln -sfn "$mold_selected" "$BIN/$MOLD_NAME"
  ln -sfn "$mold_selected" "$BIN/ld$(ref_suffix "$MOLD_REF").mold"
  ln -sfn "$mold_selected" "$BIN/mold"
  ln -sfn mold "$BIN/ld.mold"
  log "mold: $mold_banner ($mold_provenance)"
fi

# ---------------------------------------------------------------------------
# wild
# ---------------------------------------------------------------------------
WILD_NAME="wild$(ref_suffix "$WILD_REF")"
if ! want wild; then
  :
elif have "$WILD_NAME"; then
  log "wild already present: $("$BIN/$WILD_NAME" --version | head -1)"
else
  log "building wild ${WILD_REF} (-C target-cpu=native)"
  command -v cargo >/dev/null || { echo "cargo is required" >&2; exit 1; }
  WILD_DIR="$SRC/wild-src$(ref_suffix "$WILD_REF")"
  if [[ ! -d "$WILD_DIR/.git" ]]; then
    rm -rf "$WILD_DIR"
    git clone --filter=blob:none https://github.com/davidlattimore/wild.git "$WILD_DIR"
  fi
  git -C "$WILD_DIR" fetch --filter=blob:none origin --tags >/dev/null 2>&1 || true
  checkout_ref "$WILD_DIR" "$WILD_REF"
  log "wild source: $(git -C "$WILD_DIR" describe --tags --always) $(git -C "$WILD_DIR" rev-parse --short HEAD)"
  # The binary lives in the `wild-linker` package; building the whole
  # workspace also builds linker-diff and the benchmark runner, which we
  # never invoke and which roughly doubles the build.
  ( cd "$WILD_DIR" && \
    RUSTFLAGS="-C target-cpu=native" \
    cargo build --release -j "$JOBS" -p wild-linker --bin wild )
  install -m755 "$WILD_DIR/target/release/wild" "$BIN/$WILD_NAME"
  log "wild: $("$BIN/$WILD_NAME" --version | head -1)"
fi

# ---------------------------------------------------------------------------
# bfd 2.47 (pinned) — the project's reference GAS/bfd version
# ---------------------------------------------------------------------------
# The codegen/oracle docs pin binutils 2.47 (scripts/README.md §"Oracles").
# The system bfd can be any distro version, so when it is NOT already 2.47 we
# restore the pinned program set from the reviewed GitHub-only binary cache.
# That honours the "GAS / bfd 2.47" preference without a per-run source build.
BINUTILS_VERSION=2.47
if ! want bfd; then
  :
elif have ld.bfd-2.47; then
  log "bfd 2.47 already present: $("$BIN/ld.bfd-2.47" --version | head -1)"
elif command -v ld.bfd >/dev/null && ld.bfd --version | grep -q "$BINUTILS_VERSION"; then
  install -m755 "$(command -v ld.bfd)" "$BIN/ld.bfd-2.47"
  install -m755 "$(command -v as)"  "$BIN/as-2.47"
  log "bfd 2.47 (system): $(ld.bfd --version | head -1)"
else
  log "installing bfd 2.47 from the reviewed GitHub-only binary cache"
  bu_prefix="$SRC/bu-$BINUTILS_VERSION/prefix"
  bash "$REPO/scripts/ensure_binutils_247_binary.sh" --prefix "$bu_prefix"
  cat > "$BIN/ld.bfd-2.47" <<WRAP
#!/bin/sh
exec "$bu_prefix/bin/ld" "$@"
WRAP
  cat > "$BIN/as-2.47" <<WRAP
#!/bin/sh
exec "$bu_prefix/bin/as" "$@"
WRAP
  chmod 755 "$BIN/ld.bfd-2.47" "$BIN/as-2.47"
  log "bfd 2.47: $("$BIN/ld.bfd-2.47" --version | head -1)"
fi

# ---------------------------------------------------------------------------
# lld 23.1 (pinned major) — matches the Clang 23.1 codegen oracle channel
# ---------------------------------------------------------------------------
# Built with the same "restrict the targets" trick as mold: lld itself is
# target-generic, but it links against LLVM libraries that instantiate every
# backend.  Restricting LLVM_TARGETS_TO_BUILD to X86 (the only target the
# local linker comparisons run on) cuts the build from ~1 h to ~15 min on a
# 2-core box.  A system lld whose major version matches the pin is accepted
# as-is; anything else is built from the release/23.x branch so the oracle
# tracks the same LLVM major as the pinned Compiler Explorer clang.
LLD_MAJOR=23
# `ld.lld --version` output varies by distro ("lld version 23.1.0",
# "Debian LLD 23.1.5", "LLD 23.1.6 ..."); note upstream LLVM's generic `lld`
# driver requires `argv[0] = ld.lld`, so probe `ld.lld` forms first and wrap
# via `exec` to preserve `$ORIGIN/../lib` RUNPATHs.
find_matching_lld() {
  local cand b
  for cand in \
      "$(command -v "ld.lld-$LLD_MAJOR" 2>/dev/null || true)" \
      "$(command -v ld.lld 2>/dev/null || true)" \
      "$HOME/.cache/lccc/agent-toolchains/bin/ld.lld" \
      /var/tmp/llvm-"$LLD_MAJOR".*/bin/ld.lld \
      "$(command -v "lld-$LLD_MAJOR" 2>/dev/null || true)" \
      "$(command -v lld 2>/dev/null || true)"; do
    [[ -n $cand && -x $cand ]] || continue
    b=$("$cand" --version 2>/dev/null | head -1) || b=''
    if [[ $b =~ (lld|LLD)[^-]*${LLD_MAJOR}\.[0-9] ]]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

lld_provenance=''
if ! want lld; then
  :
elif have ld.lld && "$BIN/ld.lld" --version 2>/dev/null | grep -Eq "(lld|LLD)[^-]*${LLD_MAJOR}\.[0-9]"; then
  lld_provenance=$("$BIN/ld.lld" --version | head -1)
  log "lld already present: $lld_provenance"
elif found_lld=$(find_matching_lld); then
  found_lld=$(CDPATH= cd -- "$(dirname "$found_lld")" && pwd)/$(basename "$found_lld")
  printf '#!/bin/bash\nexec %q "$@"\n' "$found_lld" > "$BIN/ld.lld"
  chmod 755 "$BIN/ld.lld"
  ln -sfn ld.lld "$BIN/lld"
  lld_provenance="$("$BIN/ld.lld" --version | head -1) ($found_lld)"
  log "lld (pre-installed): $lld_provenance"
else
  log "building lld from LLVM release/${LLD_MAJOR}.x (X86 backend only)"
  command -v cmake >/dev/null || { echo "cmake is required" >&2; exit 1; }
  command -v ninja >/dev/null || { echo "ninja is required for the lld oracle build" >&2; exit 1; }
  if [[ ! -d "$SRC/llvm-src/.git" ]]; then
    rm -rf "$SRC/llvm-src"
    git clone --depth 1 --branch "release/${LLD_MAJOR}.x" \
      https://github.com/llvm/llvm-project.git "$SRC/llvm-src"
  else
    git -C "$SRC/llvm-src" fetch --depth 1 origin "release/${LLD_MAJOR}.x" && \
    git -C "$SRC/llvm-src" reset --hard FETCH_HEAD
  fi
  # Configure the MONOREPO root (llvm/), not the lld/ subdirectory: `cmake
  # -S lld` runs find_package(LLVM) and happily adopts a DISTRO LLVM of a
  # different major (e.g. Debian's llvm-19), after which lld's sources fail
  # against their own newer headers (measured: DWARFDebugLine.h, 4-arg vs
  # 5-arg constructor mismatch).  The monorepo build uses its own headers and
  # libraries by construction — the only self-consistent setup.  The GCC
  # driver is forced for the same reason: a distro clang can leak its private
  # headers into the translation units.
  cmake -S "$SRC/llvm-src/llvm" -B "$SRC/llvm-src/build" -G Ninja \
        -DCMAKE_C_COMPILER=cc -DCMAKE_CXX_COMPILER=g++ \
        -DCMAKE_BUILD_TYPE=Release \
        -DLLVM_TARGETS_TO_BUILD=X86 \
        -DLLVM_ENABLE_PROJECTS=lld \
        -DLLVM_INCLUDE_TESTS=OFF \
        -DLLVM_INCLUDE_BENCHMARKS=OFF \
        -DLLVM_INCLUDE_EXAMPLES=OFF \
        -DLLVM_ENABLE_ASSERTIONS=OFF \
        -DLLVM_PARALLEL_LINK_JOBS=1 \
        -DCMAKE_C_FLAGS="-O2 $NATIVE" \
        -DCMAKE_CXX_FLAGS="-O2 $NATIVE" \
        -DCMAKE_INSTALL_PREFIX="$SRC/llvm-inst"
  # The `lld` target drags in exactly the LLVM libraries it links against,
  # not the rest of the toolchain's targets.
  cmake --build "$SRC/llvm-src/build" --target lld -j "$JOBS"
  cmake --install "$SRC/llvm-src/build" --component lld \
      2>/dev/null || cmake --install "$SRC/llvm-src/build"
  cat > "$BIN/ld.lld" <<WRAP
#!/bin/sh
exec "$SRC/llvm-inst/bin/ld.lld" "\$@"
WRAP
  chmod 755 "$BIN/ld.lld"
  ln -sfn ld.lld "$BIN/lld"
  lld_provenance="$(git -C "$SRC/llvm-src" rev-parse HEAD 2>/dev/null || echo unknown) (release/${LLD_MAJOR}.x, X86 backend only)"
  log "lld: $(\"$BIN/ld.lld\" --version | head -1)"
fi

# Record the resolved oracle revisions so session docs can cite exact
# versions instead of an unreproducible "HEAD".  mold/wild are built from
# git HEAD by policy, but WHICH head must be auditable after the fact.
{
  echo "# LCCC linker oracle revisions (recorded $(date -u +%Y-%m-%dT%H:%M:%SZ))"
  if [ -n "$mold_provenance" ]; then
    printf 'mold:  %s (%s)\n' "$mold_banner" "$mold_provenance"
  fi
  for d in "$SRC"/wild-src*; do
    [[ -d "$d/.git" ]] && echo "wild:  $(basename "$d"): $(git -C "$d" describe --tags --always 2>/dev/null) $(git -C "$d" rev-parse --short HEAD 2>/dev/null)"
  done
  if [ -n "$lld_provenance" ]; then
    echo "lld:   $lld_provenance"
  elif [[ -d "$SRC/llvm-src/.git" ]]; then
    echo "lld:   $(git -C "$SRC/llvm-src" rev-parse HEAD 2>/dev/null || echo unknown) (release/${LLD_MAJOR}.x, X86 backend only)"
  fi
  echo "binutils (bfd/as reference): $BINUTILS_VERSION"
} > "$BIN/ORACLE_REVISIONS.txt"

cat <<EOF

Oracles ready in $BIN
Add it to PATH:

    export PATH="$BIN:\$PATH"

Then:

    tests/linker/run_linker_tests.py
    tests/linker/real_workloads.py


Resolved revisions: $BIN/ORACLE_REVISIONS.txt
EOF
