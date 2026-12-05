# FOLLOWUP 2026-12-05 — FEX transplant audit + the shift-pair mask gap

Two jobs this session, in the order the standing order asks for them: audit
FEX-Emu for anything worth transplanting, then continue the LLVM
missed-optimization campaign with whatever the audit did not supply.

## 1. FEX-Emu audit — result: no code transplant, three near-misses recorded

Full analysis in [`AUDIT-2026-12-05-FEX-TRANSPLANT.md`](AUDIT-2026-12-05-FEX-TRANSPLANT.md).
Summary of the six candidates and why each was rejected:

| FEX source | idea | verdict |
|---|---|---|
| `RedundantFlagCalculationElimination.cpp` | flag liveness drives flag-free forms | **already implemented, and finer**: `bit_idioms_compare_dominance` / `bit_idioms_observe` make flags a *demand* property |
| `RegisterAllocationPass.cpp` | furthest-first eviction, `NextUse += 100000` for remat constants | **lccc is ahead**: `LiveRange::remaining_cost` is position-relative *and* per-use-frequency weighted; FEX uses one scalar next-use |
| `atomic_segmented_bitmap_allocator` | 3-bucket lock-free JIT buffer | only relevant to a persistent JIT; lccc has none. Reference design recorded |
| `MemoryModelEmulation.md` | x86-TSO on ARM | inapplicable: lccc compiles natively per target |
| `VEXTables.cpp` (142 KB) | machine-readable x86 opcode/prefix table | a *third* authority where two already exist (GAS 2.47 sweep + Intel SDM audit); emulator-facing, so it lacks encoding detail lccc needs |
| `ALUOps.cpp` PDep/PExt | bit-set-iterating fallback | no C-level trigger reaches lccc's emulation path today; deferred until a reproducer exists |

That last row is the one honest piece of latent value: if lccc must lower
`__builtin_ia32_pdep_di` on a target without BMI2 (i686, `-mno-bmi2`), FEX's
`0x80.pl`-lineage loop is shorter than a per-bit loop. It stays unimplemented
because the campaign's own rule is that a pattern needs a reproducing program
before it gets code — and none exists.

## 2. LLVM campaign — the shift-pair gap (measured, fixed)

### The gap

`(x >>u k) << k` and `(x << k) >>u k` — align-down and field-extract, which
appear in every allocator, hash table and byte/nibble extractor — are a single
`AND` with a contiguous run mask. lccc folded only the `(x << k) >>u k`
direction, whose consumer is the `LShr`; the mirror `Shl(LShr(x, k), k)`, which
is what a source-level `(uint32_t)(x >> 16) << 16` produces, kept two dependent
shifts:

```c
unsigned shl_lshr_pair(unsigned x){ return (x >> 6) << 7; }   /* not a fold: counts differ */
unsigned lshr_shl_same(unsigned x){ return (x >> 6) << 6; }   /* the fold target      */
```

Before this change (`-O2 -march=x86-64-v3 -fwrapv`), lccc:

```asm
lshr_shl_same:
    shrl $6, %edi
    shll $6, %edi
    movl %edi, %eax
    ret
```

After:

```asm
lshr_shl_same:
    andl $67108863, %edi
    movl %edi, %eax
    ret
```

One instruction fewer, and — the part that matters on Raptor Lake — the AND has
no dependency on an intermediate shift result, so a shifted address or a
field-extract chain no longer serialises through two SHL/SHR latencies.

**Honest accounting:** GCC 16.2 folds this shape (`movl %edi,%eax; andl $-64,%eax;
ret`) and Clang 23 folds it, so this closes a gap rather than opening a lead. It
was a real gap — lccc emitted two dependent shifts where both oracles emitted
one instruction — and it was invisible to instruction counting of the corpus
because `(x >> k) << k` is rare enough in the benchmark set to not move the
total. The A/B above is the evidence, not the survey.

### Why the two orders need separate matchers

`fold_shift_pair_into_mask` (existing) folds `(x << k) >>u k` → `x & ((1 << (W-k)) - 1)`.
`fold_lshr_shl_pair_into_mask` (new) folds `(x >>u k) << k` → `x & ~((1 << k) - 1)`.
Both call one shared `shift_pair_to_mask(dest, source, ty, bits, amount, keep_low)`
so the mask construction and the immediate-encoding guard exist exactly once.

**The guard is the interesting part, and it is asymmetric.** A mask is only
worth folding when the target can encode it as an immediate; otherwise it must be
materialised and the pair is cheaper:

* keep-low direction, mask has `W - k` significant bits → fold only when
  `W - k <= 32` (x86 sign-extended imm32). This is the pre-existing documented
  refusal: `(x << 1) >>u 1` on u64 became `movabsq $0x7fff…; andq`, found in
  clang-c/C2y/n3369_3.c.
* clear-low direction, mask is `-(1 << k)` → fold only when `k <= 31`. `k == 32`
  on u64 gives `0xffffffff00000000`, which is **not** an imm32, so `>> 32 << 32`
  on u64 keeps its pair — the same shape LLVM's instcombine refuses.

### The bug this session's own test caught

The first implementation reused the keep-low mask (`(1 << (W-k)) - 1`) for the
mirror direction. That is `(x >> k) << k == x >> k`, which is wrong for every
`x` with a bit above `k`. The exhaustive test
(`lshr_shl_mask_matches_the_pair_exhaustively`, every value of the 8- and
16-bit rings) failed immediately with `U8 k=1: mask must clear exactly the low k
bits — left: 127, right: 254`, and the implementation was corrected before the
build was accepted. This is the campaign's protocol working as designed: the
matcher was written from the identity, and the exhaustive test — not review —
established which of the two masks the identity actually names.

### Tests added

* `lshr_shl_mask_matches_the_pair_exhaustively` — all of the 8- and 16-bit rings,
  every legal `k`, comparing against a two-step evaluation of the *pair*.
* `lshr_shl_mask_matches_boundaries_at_32_and_64` — boundaries, ring edges,
  powers of two around the fold threshold, plus a deterministic 64-value sweep,
  and the admission predicate asserted in both directions.
* `lshr_shl_mask_refuses_non_identities` — `AShr`, mismatched counts, `k == 0`,
  `k >= W`, and a truncating cast between the shifts.
* `lshr_shl_mask_is_a_skip_of_the_unfoldable_shapes_only` — the imm32 boundary in
  both directions, including the `-2` mask check.

The existing keep-low tests are unchanged and still pass, which is the
regression half of the gate.

## 3. What is still open

* `(x << k) >> k` where the inner `Shl` has another live use — LLVM's
  `#248371` shape. lccc rewrites only the consumer and lets DCE remove the
  shifts, so a second use currently blocks the fold. A demand-aware variant
  would keep the `Shl` and still fold the consumer; the profitability question
  is whether one more instruction is worth it when the shift is already live.
* Windows of the same family on AArch64 (`UBFX`/`SBFX` selection for these
  masks) — x86 gained the single `AND` automatically because the *IR* now has
  it, but a mask of the form `1…10…0` is exactly `AND #imm` on AArch64 and has
  not been verified there.
* The FEX `PDEP`/`PEXT` fallback, blocked on a C-level reproducer.
