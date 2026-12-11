# STATE OF WORK: branch `arena/3ad887b6-lccc`, PR #1266

## Status: CI GREEN

Head **`b6ad8e5`**, 14 commits on base `6e9cc69`, working tree clean.
CI run `48663175276` = **25/25 jobs success**. `origin/main` is still
`6e9cc69`, i.e. this branch is rebased on the current main tip (0 commits
behind), so the re-base requirement is satisfied by construction.
Deliverable snapshot: `/home/user/ms178-1.patch` (14 commits, 174864 B).

Green workflows for `b6ad8e5`: CI (25/25), Debian exact-version oracle,
IPA-PTA and live-range shrinkage, Relocation and PGO red-team contracts,
CachyMod kernel (skipped, unchanged behaviour). Targeted compiler research
was still in its long Callgrind job at last poll; it passed on the previous
two heads (`489c176`, `efcfa46`) with no code change in between beyond docs
and tests.

## What this branch does

Native AVX-512 mask operands for inline asm (`41a0e17` and its follow-ups),
then a set of defects found by red-teaming that work:

1. `cache-lock.json` pinned a Rust cache asset the release does not publish
   (`6cb5184`) -- proven by the cache-restore job going green.
2. **A one-byte `"k"` operand was one byte treated as two** (`5ed71ad`).
   `kmovw` on an 8-bit memory operand: over-read going in, two-byte
   over-write coming out. Measured corruption: `p[2]` zeroed instead of
   `0x33`. Fixed with an exact-size move (`kmovb` under AVX512DQ, else a
   byte register), on both backends.
3. The store scratch could be the destination's address register (`5ed71ad`).
4. `reg_to_8l` on a 32-bit name produced `%r10db` (`5ed71ad`).
5. i686 offered `%esi`/`%edi` as byte carriers, which name no byte register
   (`c5e140a`).
6. `store_output_from_reg` crossed the 300-line census (`efcfa46`) -- fixed
   by extracting `store_mask_output`/`store_mask_byte`, not by raising the
   ratchet.
7. Redundant bridge-register scans in both input arms (`489c176`).

## Verification actually performed

* 12/12 configurations (x86-64 + i686 x `-O0`/`-O2`/`-O3` x with/without
  `-mavx512dq`) preserve neighbours at 8/16/32/64 bits.
* `asm_mask_register_operands.c`: 38 checks per configuration, both ISAs;
  GCC 16.2 passes the same file.
* `check_x86_asm_register_operands.py`: PASS, 18 shapes / 19 diagnostics /
  600 generated statements equal to GCC's.
* `check_param_home_contracts.py`: `PARAM_HOME_CONTRACTS_OK`, 13 checks,
  including the census ratchet at 232.
* `run_correctness.py`: 67/67.
* corpus `test_slp_patchset_hardening.py`: 12/12.
* `audit_census.py --check`: PASS, no metric grew.

## Remaining known gap (measured, designed, NOT implemented)

Asm `"+k"`/`"+r"` outputs have no register home, so they round-trip through a
slot: `r16` costs lccc 7 instructions where GCC 16.2 emits 3; `"+r"` is
identical. Full analysis, the aliasing hazard, and the five properties a
correct fix must establish are in
`engineering/DESIGN-asm-output-homes-2026-12-10.md`. Scoped separately
because it changes the register allocator, not the emitter, and every shape
is currently proven.

## Environment notes

* `origin/main` = `6e9cc69`; rebasing is a no-op today.
* Local oracle: GCC 16.2 (`$HOME/.cache/lccc-toolchains/gcc-16.2/gcc-16/bin`).
  Clang 23.1.7 and ICX 2026.2 are **not** obtainable in this sandbox (release
  asset bodies are unreachable, Intel PPA is not allowlisted); the hosted CI
  has them and its ICX lane passes.
* 32-bit disambiguation shim lives at `/tmp/m32shim/bin/gcc` (ephemeral).
