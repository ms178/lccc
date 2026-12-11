# STATE OF WORK: branch `arena/3ad887b6-lccc`, PR #1268

## Status: CI GREEN

Head **`651987d`**, 8 commits on base `e04a03e` (the merge of PR #1266),
working tree clean. **29 checks success, 0 failures**, 3 skipped by design
(CachyMod needs a kernel tree). PR #1268 is `MERGEABLE` / `CLEAN`.
Deliverable snapshot: `/home/user/ms178-1.patch` (8 commits).

PR #1266 was merged at `5ec30c4` while this branch continued past it; the
work below was rebased onto the merge commit and carries its own PR. The
re-base-against-latest-main requirement is satisfied by construction:
`e04a03e` *is* the current tip.

## Pre-AVX-512 register-allocation defects (this PR)

Found by compiling a shape matrix of register constraints against GCC 16.2
and comparing emitted instruction counts. All four were reproduced
minimally, root-caused to a specific predicate, and fixed there.

1. **`"Q"` over-saved the whole callee-saved file.** A statement with one
   `"Q"` operand paid six pushes and six pops -- 14 instructions where GCC
   emits 3 -- because the constraint letter alone forced the conservative
   reservation. `"Q"` draws from `%rax`, `%rcx`, `%rdx` and only then
   `%rbx`, so the rule now models that pool: one register of demand per
   operand, three caller-saved, `%rbx` alone on overflow. Four `"Q"`
   operands push exactly `%rbx`, as GCC does.

2. **`"Q"` counted for nothing in the scratch demand** and its clobbers were
   read through a table that only knows callee-saved names. Together those
   turned a clobbered `"Q"` statement into an unsaved use of `%rbx`: a
   genuine miscompile, caught by the CI `check_rmwcc_mem_operand` contract,
   not by the probes.

3. **i686 gave `"Q"` to `%esi`/`%edi`**, which have no high-byte name, so a
   `%h` template printed `%esi` where a two-byte access was meant. `"Q"` now
   has its own `QReg` kind on i686, allocated like x86-64's.

4. **i686 spent callee-saved registers before caller-saved `%eax`.** The
   pool listed `%eax` after `%esi`/`%edi`, so two generic operands cost four
   pushes. The order is now every caller-saved register ahead of every
   callee-saved one, and both predictions of that walk were corrected with
   it (the caller-saved prefix is three registers, and saturation is a
   strict `>`, not `>=`).

5. **A template could name a flag output** (`%0` where operand 0 is
   `"=@cc..."`). GCC rejects that with `invalid 'asm': invalid use of asm
   flag output`; lccc emitted `addl %edx, %` -- an empty destination -- and
   reported success. Now diagnosed at parse time in GCC's words, scoped to
   `%N` so `%lN` label references are unaffected.

`tests/regression/asm_high_byte_registers.c` covers the value-level shapes
(one operand, four operands, mixed with `"r"`, with and without clobbers)
in both modes at `-O0`/`-O2`/`-O3`.

## Measured gap left open

The inline-asm **output home** is not chosen by the register allocator:
`allow_inline_asm_regalloc` is `false` at every production call site, so an
output whose value continues in a register is written to a scratch register
and then copied -- `movq %rdi,%rcx; addl %esi,%ecx; movl %ecx,%ecx;
movl %ecx,%eax` where GCC emits `movl %edi,%eax; addl %esi,%eax`. Flipping
that gate is architectural, and the scoped design for it is
`engineering/DESIGN-asm-output-homes-2026-12-10.md`. This is the single
remaining source of the 6-vs-3 instruction gap on a tied `"+r"` statement.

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
