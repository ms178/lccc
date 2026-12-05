# FEX-Emu (ms178/lccc transplant audit) — 2026-12-05

Source: `https://github.com/FEX-Emu/FEX` at `18f5d52` (`--depth 1`, 2026-12-05).
FEX is an x86-64-on-AArch64 user-space emulator: a decoder + SSA IR + optimizing
JIT.  It is *not* a C compiler, so the transplant value is in ideas that make
generated code cheaper to run and cheaper to compile, not in C frontend work.

## What is worth taking

### 1. Flag-liveness / redundant-flag elimination (IR pass) — CONCEPT, no code
FEX models the x86 flags (N/Z/C/V/A/P) per instruction and rewrites an operation
into a flag-free variant when no surviving consumer reads the flags
(`RedundantFlagCalculationElimination.cpp`).  **This is already the design of
lccc's comparison-consumer tracking** (`bit_idioms_compare_dominance`,
`bit_idioms_observe`), so there is nothing to port.  It does confirm the design:
flag materialisation must be a *demand* property, never an eager by-product.

### 2. Constrained register allocator with remat-priority spilling — CONCEPT
`RegisterAllocationPass.cpp` uses furthest-first eviction with one twist worth
remembering: **a rematerialisable node is preferred over a spilled one by
`NextUse += 100000`**, i.e. constants are evicted first and re-created rather
than round-tripped through a slot.  lccc's `LiveRange`/`LinearScanAllocator`
already prices remat through `remaining_cost` + `cost_boost`, and its
`select_evict_victim` (mode 6) uses a position-relative model that is strictly
finer than FEX's (FEX uses one scalar next-use, not per-use block frequency).
**Conclusion: lccc is ahead here; do not port.**

### 3. `atomic_segmented_bitmap_allocator` + `atomic_bitset` — CONCEPT, narrow
A three-bucket, lock-free JIT code-buffer allocator with `MADV_DONTNEED`-based
`clear()`.  Only relevant if lccc ever grows a *persistent* JIT; its linker and
PE writer allocate from a plain arena today.  **Record as a reference design,
implement nothing.** (`src/backend/elf_writer_common` would be the seam.)

### 4. Deferred-signal / TSO emulation — NOT APPLICABLE
`MemoryModelEmulation.md` is about emulating x86-TSO on ARM.  lccc compiles
native code for each target; there is no guest memory model to emulate.

### 5. X86 opcode tables (142 KB `VEXTables.cpp` etc.) — DATA, useful as an oracle
FEX's tables are a *machine-readable* encoding of every x86-64 opcode with its
operand sizes and prefix rules.  lccc's assembler has its own encoding tables.
A cross-check script (FEX table vs `scripts/gas_table_sweep.py` goldens) would
add a second independent authority for opcode/prefix legality.  **Low priority
because lccc already cross-references GAS 2.47 and the Intel SDM directly** —
two authorities already exist, and FEX's tables are emulator-facing (they
exclude encoding details lccc needs).

### 6. Soft `PDEP`/`PEXT` sequences — CONCEPT, for the *fallback path only*
`ALUOps.cpp` contains a bit-set-iterating PDEP emulation (`0x80.pl` lineage) and
a `clz`-stepping PEXT loop.  lccc only emits hardware `pdep`/`pext` when BMI2 is
enabled; where it must emulate (i686, or `-mno-bmi2`), FEX's shorter loop is a
better fallback than a naive per-bit loop.  **Deferred: needs a demonstrated
C-level trigger (`__builtin_ia32_pdep_di` under `-mno-bmi2`) before adding
code; no such trigger exists in the corpus today.**

## Measured conclusions

Nothing in FEX changes lccc's generated code today.  The audit's concrete
output is negative: three candidate transplants were checked against the
existing implementation and found already implemented or inapplicable, which is
recorded here so the next agent does not repeat the survey.

The two genuine, *measured* wins available in this session came from the LLVM
missed-optimization campaign instead — see
`docs/FOLLOWUP-2026-12-05-fex-audit-and-shift-mask.md`.
