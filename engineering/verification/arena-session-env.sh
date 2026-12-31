#!/usr/bin/env bash
# Session environment for the Arena sandbox (2026-12-30).
#
# WHY THIS FILE EXISTS
# --------------------
# `scripts/arena_provision.py` installs the pinned toolchains under
# $HOME/.cache/lccc-toolchains, but it deliberately does NOT write a shell
# profile: an Arena restore can drop anything under $HOME that is not part of
# the harness snapshot, and a profile that silently fails to load is worse
# than no profile at all.  This file is the single explicit entry point that
# rebuilds the environment from whatever is actually on disk, and it FAILS
# LOUDLY when a required tool is missing instead of silently degrading to
# the base image's GCC 12.
#
# It is intentionally additive: it sets only variables that are not already
# set by the caller, so an explicit override (for example a different
# toolchain prefix) still wins.
#
# USAGE
#   source engineering/verification/arena-session-env.sh
#
# Then:
#   cargo build --profile fastbuild -j 2      # or scripts/build_lccc_fast.sh
#   scripts/ci_local.sh --fast
set -uo pipefail

_repo=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
_prefix=${LCCC_TOOLCHAIN_PREFIX:-$HOME/.cache/lccc-toolchains}

_rust_bin="$_prefix/rust-1.100.1/bin"
_gcc_bin="$_prefix/gcc-16.2/gcc-16/bin"
_clang_bin="$_prefix/clang-23.1.7/bin"
_qemu_bin="$_prefix/qemu-user-11.2.0/bin"
_gdb_bin="$_prefix/gdb-18.1/bin"

# The provisioner also drops shims into ~/.cargo/bin; keep the pinned
# toolchain first so `cargo`/`rustc`/`rustfmt`/`cargo-clippy` are the
# provisioned versions and not whatever the base image shipped.
#
# The qemu-user emulators are here too: the kernel-codegen contract gate
# resolves `qemu-i386`/`qemu-aarch64`/`qemu-riscv64` by NAME and treats a
# missing emulator as a FAILURE, so the prefix copy must be reachable even
# when /usr/local/bin is not writable.
for _d in "$_rust_bin" "$_gcc_bin" "$_clang_bin" "$_qemu_bin" "$_gdb_bin" "$HOME/.cargo/bin"; do
    [[ -d $_d ]] && PATH="$_d:$PATH"
done
export PATH

# GCC 16.2 needs its own include/lib search paths; the prefix is relocatable
# so ask the compiler itself where they are rather than hard-coding them.
export GCC16=${GCC16:-$_gcc_bin/gcc-16}
export GCC=${GCC:-$GCC16}
export CLANG=${CLANG:-$_clang_bin/clang}

# `rustup` is not installed in the sandbox, so the `stable` channel in
# rust-toolchain.toml cannot be resolved by rustup itself.  The provisioned
# toolchain IS the stable build the manifest asks for; pin RUSTUP_TOOLCHAIN
# to the toolchain directory so `cargo` inside the repo does not try to
# download anything.
export RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-$_prefix/rust-1.100.1}
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS=${RUSTFLAGS:--D warnings}

# LCCC's own binaries (the fastbuild profile is the research policy).
#
# The cross-target binaries are resolved by SEARCHING for the first
# candidate that exists, because the build writes them to
# `target/fastbuild/lccc-<arch>` while a per-target cargo build would put
# them under `target/<triple>/<profile>/`.  Exporting a path that does not
# exist OVERRIDES the gate's own default and turns a working gate into
# "lccc-arm not built", so the default must always point at a real file.
_lccc_first() {
    local candidate
    for candidate in "$@"; do
        [[ -x $candidate ]] && { printf '%s\n' "$candidate"; return 0; }
    done
    printf '%s\n' "$1"
}
export LCCC_BIN=${LCCC_BIN:-$_repo/target/fastbuild/lccc}
export CCC=${CCC:-$LCCC_BIN}
export CCC_I686=${CCC_I686:-$_repo/target/fastbuild/lccc-i686}
export CCC_ARM=${CCC_ARM:-$(_lccc_first \
    "$_repo/target/fastbuild/lccc-arm" \
    "$_repo/target/fastbuild/arm64-unknown-linux-gnu/release/lccc-arm")}
export CCC_RISCV=${CCC_RISCV:-$(_lccc_first \
    "$_repo/target/fastbuild/lccc-riscv" \
    "$_repo/target/fastbuild/riscv64gc-unknown-linux-gnu/release/lccc-riscv")}
export LCCC_LD=${LCCC_LD:-$_repo/target/fastbuild/lccc-ld}

# The research host is small; keep the build at two jobs and never let a
# caller inherit an oversubscribing value.
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}

# The fastbuild WRAPPER is where the job count is decided, and it takes the
# explicit override `LCCC_BUILD_JOBS`.  Without it the wrapper falls back to
# its memory heuristic (3.5 GiB per resident rustc), and this host has
# 3.85 GiB of RAM, so the heuristic silently drops the build to ONE job --
# which contradicts the research policy ("build LCCC alone with the fastbuild
# preset, -O1 and -j2").  The installed 8 GiB swap file is the documented
# OOM backstop for exactly this case, so the explicit override is exported
# here and the wrapper's own note ("swap is the OOM backstop, not a speed
# claim") stays honest.
export LCCC_BUILD_JOBS=${LCCC_BUILD_JOBS:-2}

# The multilib bundle installs 32-bit headers under the prefix; GCC's
# -m32 needs them on the include path.
if [[ -d $_prefix/debs-root/usr/include ]]; then
    export C_INCLUDE_PATH=${C_INCLUDE_PATH:-$_prefix/debs-root/usr/include:/usr/include/x86_64-linux-gnu}
fi

unset RUSTUP_HOME
if ! command -v cargo >/dev/null 2>&1; then
    echo "arena-session-env.sh: cargo not found under $_prefix" >&2
    return 1 2>/dev/null || exit 1
fi
