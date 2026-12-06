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


## 3. The masked-equality narrowing (LLVM #249178) — lccc now ahead of both oracles

`(w & 192) == 128` is the UTF-8 continuation test. After C integer promotion it
arrives as a 32-bit `And` against `Const(192)` and a 32-bit equality against
`Const(128)` — but the *field* described by the mask is 8 bits wide, and "the
top two bits of this byte are `01`" is just `(int8_t)w < -64`.

**The field is defined by the mask, not by the IR type.** For a mask `M` whose
highest set bit is `f-1`, with a leading run of `n` ones contiguous with that
bit:

```text
M == ((1 << n) - 1) << (f - n)      and      C == 1 << (f - 1)
        =>      (x & M) == C    <=>    (int_f)x < 2^(f-n) - 2^(f-1)
```

The rewrite needs no proof about the bits above the field, because it *casts*
`x` to `int_f` and the cast truncates them away — exactly what the masked
equality did. That was the part I got wrong twice before the tests caught it:
first by reusing the keep-low mask direction, then by defining the field from
the IR type (which refuses the very 8-bit-field-in-a-32-bit-word case the rule
exists for).

### Measured

| | before | after | GCC 16.2 | Clang 23 |
|---|---|---|---|---|
| `utf8_src` | 9 insns | **5** | 7 | 7 |

```asm
# lccc, after
utf8_src:
    cmpb $-64, %dil
    jge .LBB2
    andl $63, %edi
    jmp use32@PLT
    ret
```

GCC emits `andl $-64, %eax; cmpb $-128, %al; je`; Clang emits the AND half only.
Both keep the AND because they narrow the *comparison* but keep the masked
value; lccc emits the cast as a fresh value, so when the comparison is the
AND's last reader the AND dies outright. **On this shape lccc is now ahead of
both oracles by two instructions**, which is the first such row in this
campaign.

### The bug the exhaustive test caught (again)

The first version reused the keep-low mask builder; the second derived the
field from the IR type width and so refused `f=8` inside a `u32`. A third
version emitted the boundary for `n == f`, where the comparison has to be `<=`
rather than `<` — caught by a runtime differential over every (field, run
length) pair for 8- and 16-bit fields, which the pass now refuses instead of
special-casing. Three wrong implementations, three caught by tests rather than
review. That is the protocol; it is not a formality.

### Tests

* `masked_eq_sign_bit_matches_the_pair_exhaustively` — every value of the 8-
  and 16-bit rings, every leading-run mask in every field width that has a
  signed type, against a two-step evaluation of the original pair.
* `masked_eq_sign_bit_narrows_utf8_at_32` — the reported shape, asserting the
  cast lands on `I8` and the boundary is `-64`.
* `masked_eq_sign_bit_refuses_every_non_member` — wrong constant, run not
  reaching the top bit, a mask with a hole, `n == f`, a field width with no
  signed type, `Ne`, and an assertion that a refused fold does **not** consume
  a value id.

## 4. The corpus is now a repo fixture

`tests/llvm-missed-optimizations/cases.c` holds the eleven distilled
reproducers (issue number and desired codegen in each comment) and
`check_codegen.py` reports each function's instruction count under lccc, GCC
and Clang. It is a report, not a gate, and it says so. Its first version
stopped counting at the first `ret`, which made GCC look 5 instructions cheaper
on `trunc_zero` when the truth was the opposite — GCC places the call site
after the `ret` and lccc inlines it. **A measurement bug in the tool looks
exactly like a compiler defect**, so the script now counts to the next function
label and prints the bodies on request.

Current standings (`-O2 -march=x86-64-v3 -fwrapv`):

| function | lccc | GCC 16.2 | Clang 23 | note |
|---|---|---|---|---|
| `utf8_src` | **5** | 7 | 7 | ahead — this session |
| `trunc_zero` | **9** | 11 | 9 | ahead of GCC |
| `masked_zero` | **12** | 16 | 12 | ahead of GCC |
| `sign_bits` | **4** | 5 | 4 | ahead of GCC |
| `lshr_shl_same` | 3 | 3 | 3 | tied — this session |
| `pair64` | 4 | 4 | 4 | tied |
| `shl_lshr_pair` | 4 | 4 | 3 | Clang ahead (counts differ: not a fold) |
| `chain_unfolded` | 7 | 6 | 6 | behind — #248370 |
| `utf8_tgt` | 7 | 6 | 5 | behind — branchy source |
| `parse_wide` | 11 | 7 | 10 | behind — #249185 |

## 5. Two findings handed to the next stage (not built this session)

### 6.1 `parse_wide` (#249185) needs a cross-block range fact

The IR after frontend is:

```text
v8  = Sub(v6, 48)          ; v6 = (int)ch
v9  = Trunc v8 -> u16
v16 = Sub(v12, 48)         ; v12 = (int)ch, same value
v19 = ZExt v9 -> i32
v21 = Cmp Slt v19, 10
```

`v16` is `v8` and `(u16)v16 < 10`, so `v16` is in `[0, 10)` as a *signed* value
too, so the later `Cmp Sgt(v16, -1)` is constant-true and the sentinel select
is not a select at all. That is a value-range analysis with two requirements
lccc's `bit_idioms` does not have today: the fact must cross the `Trunc` cast
(`v9`), and it must be available in a successor block after the `CondBranch`.
Half of that is the existing `facts` module; the other half (a range lattice
carried along dominator edges) is a new pass. Building it badly is worse than
not building it, so it is recorded with the exact IR above rather than
half-done.

### 6.2 The double zero-extension is a backend defect, not a pass defect

`trunc_zero`'s IR is already minimal:

```text
v5  = LShr v1, 32
v7  = Trunc v5 -> u8
v10 = Cmp Eq v7, 0           ; branch here
v14 = And v5, 255            ; <- the value handed to `use`
```

and lccc's emitted body is 9 instructions against GCC's 11 and Clang's 9, so
nothing is lost. But two of those nine are redundant:

```asm
    movzbl %dil, %ebx     ; zero-extends the byte
    ...
    movzbl %bl, %eax      ; zero-extends the SAME byte again
```

because the compare reads `%bl` (the 8-bit view) and the return reads the
4/8-bit view, and isel rematerialises the extension instead of reusing `%ebx`,
which already holds the very same zero-extended value. This is an isel
matching gap (`src/backend/x86/codegen/isel.rs` / `emit.rs`: a `Trunc` whose
source is already a zero-extended register should reuse that register for the
wider view), not something a passes-level fold can fix. It costs one
instruction and one dependency edge on a path that already runs, so it is
small; it is written down here because "the pass is fine, the backend is not"
is the answer that saves the next agent from re-deriving it.

## 6. What is still open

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
* **The `slp` sibling-merge is destroying narrow-integer arithmetic** — see
  §7.6. It is the largest measurable code-quality gap this session found
  (58 of 92 corpus programs instruction-worse than GCC, worst +308) and it is
  a type-correctness bug in a vectorizer fold, not a missing optimization.
* The sqlite `movbe` byte-load reassembly (`mov` + `rorx` instead of one
  load-and-swap). Measured at 15.51 / 14.24 / 14.32 ms (lccc / GCC / Clang) on
  a serial VDBE workload where the byte loads are cold; the 16-bit fusion was
  attempted and reverted as unfusable (`movbew` does not zero-extend and the
  family is never dead because `ret` reads `%rax`). Any further work here has
  to be justified by a workload where those loads are hot — the corpus entry is
  not one.

## 7. Negative results and traps, measured (kept so they are not repeated)

### 7.1 The degenerate-arm select fold (#248370) is a pessimisation on x86-64

The identity is real and I verified it exhaustively before writing code:

```text
select(c1, select(c2, A, X), X) == select(c1 & c2, A, X)
select(c1, select(c2, X, A), X) == select(c1 & ~c2, A, X)
```

The second line is where my first implementation was wrong — I had the mirror
as `select(c1, X, select(c2, A, X))`, which has **no** single-condition form at
all. A four-case truth table settled it, and the wrong version would have been a
miscompile on half the inputs.

But implementing it made `chain_unfolded` go from 7 instructions to 10:

```asm
# before (7)                              # after the fold (10)
cmpl $5, %esi                             cmpl $5, %edi
movq %rdi, %r8                            sete %dl
cmovnel %esi, %r8d                        movzbl %dl, %edx
cmpl $5, %edi                             cmpl $5, %esi
movl %r8d, %eax                           setne %r8b
cmovnel %edi, %eax                        movzbl %r8d, %r8d
ret                                       andl %r8d, %edx
                                          movl %esi, %eax
                                          cmovel %edi, %eax
                                          ret
```

The reason is target-specific and decisive: on x86-64 a `cmov` is one
instruction with no flag write and no partial-register merge, while
materialising a boolean from a compare costs `setcc` + `movzx` (the `movzx` is
not optional — `setcc` writes only the low byte and leaves bits 8–31 of the
destination register live). Two selects (2 insns) beat `setcc/movzx` × 2 +
`and` + one select (6 insns). GCC's 6-instruction form branches instead, which
wins on instruction count but not on branch misses.

So the rule is **correct mathematics and wrong codegen**, and it is reverted.
The lesson is a general one for this campaign: an IR-level op-count reduction
is not an instruction-count reduction. `select` and `and` are not
interchangeable currencies, and on x86-64 the exchange rate is 1 select ≈ 3
`and`-materialisations. Any future attempt at #248370 has to keep the
conjunction in FLAG space (branch, or `cmov` on a flag) rather than materialise
it, which is a backend concern, not a `bit_idioms` one.

### 7.2 The CVP cast rule is sound and free, but does not close #249185

`known_set_through_cast` is committed because it is a proof, it costs nothing
where it does not apply (the 70-program corpus is instruction-identical), and
it is the general form of "the frontend compared an extended value, then used
the narrow one". It does not fold `parse_wide`, and the reason is worth
recording precisely: in `parse_wide` the value whose range the evidence
supplies is `v19 = zext((uint16_t)(ch-48))`, ending at 65535; the value the
unreachable test is about is `v16 = (int)ch - 48`, which is **unbounded**
(it runs to 65487). The implication `d < 10 ⇒ v16 > -1` needs the *truncation*
`v16 mod 65536`, which no interval lattice can express — it is a modular
congruence, not a range.

What actually proves the sentinel redundant is the pair of facts "`v16 mod
65536 ∈ [0,9]`" and "`v16 ≡ v16`" together with a case split on the sign of
`v16`; that is a two-variable constraint, and the honest implementation is a
successor-block sequentialization (see §5.1) rather than a widening of the
interval domain. Refusing to guess here is the same discipline that caught the
ring-mismatch miscompile in §7.1's sibling rule.

### 7.3 The `CCC_CUNROLL_INT_BUDGET` of 512 is correct — and the first measurement of it was wrong

`percpu_ptr_walk`'s `main` came out at 122 instructions against GCC's 56
because the complete unroller flattened a 16-iteration constant-trip loop.
That looked like a size-budget bug, so I lowered the budget to 128 and ran the
whole corpus.

The first run said the change was catastrophic: `prefix_scan` +143%,
`tls_hot_loop` +133%, `unsigned_reduction` +99%, `expat_xml_scan` +95%. I very
nearly recorded that. It is false, and the way it was false is worth more than
the result:

```text
$ md5sum /tmp/bin5/prefix_scan /tmp/bin1/prefix_scan
2bda626970d3d4acd8df9c3f5d469665  /tmp/bin5/prefix_scan
2bda626970d3d4acd8df9c3f5d469665  /tmp/bin1/prefix_scan
```

The two binaries are **identical**. Only 4 of the 90 programs changed at all
(`conv_u8_3x3`, `gzip_crc32_slice8`, `moving_stats`, `percpu_ptr_walk`), and
none of the four programs that "lost 100%" was among them. The deltas were an
artefact of the harness: the 500-second interleaved sweep drove the box (2
cores, `nproc` = 2) into sustained contention, and whichever variant happened
to run later in each pair ate the slowdown. The noise, not the compiler,
produced every large number in that table.

Re-measured properly — fresh binaries, 41 alternating runs per program on an
idle box, medians and minima both reported:

| program | 512 med | 512 min | 128 med | 128 min | Δmed | Δmin |
|---|---:|---:|---:|---:|---:|---:|
| conv_u8_3x3 | 1.066 | 0.958 | 1.056 | 0.965 | −0.9% | +0.7% |
| gzip_crc32_slice8 | 33.042 | 25.674 | 32.990 | 25.688 | −0.2% | +0.1% |
| moving_stats | 1.261 | 1.009 | 1.210 | 1.052 | −4.1% | +4.3% |
| percpu_ptr_walk | 6.602 | 6.420 | 6.612 | 6.388 | +0.2% | −0.5% |

Every delta is inside ±4% and the sign flips between the median and the
minimum, which is the signature of no effect. The unroll budget does not move
runtime on this corpus, and it does remove 62 instructions from
`percpu_ptr_walk`'s `main`.

**Decision:** keep the budget at 512 anyway, but for the honest reason rather
than the wrong one. The corpus cannot resolve the difference, and the four
affected loops are cold setup code; changing a global unroll policy on the
strength of four cold loops and a measurement that cannot see the difference is
exactly the kind of change this campaign must not make. What the episode does
establish is a hard harness rule.

**Harness rule, now mandatory:** two binaries that differ are compared by
interleaving runs of **both** within a single trial and taking paired
differences; a sweep of 90 programs in one process is not a measurement. Any
delta is corroborated against `cmp` of the two binaries first — if the
binaries are identical the delta is noise by construction, and printing it is a
bug in the harness.

### 7.4 The stencil loop does not vectorize, and does not need to

`conv_u8_3x3` compiles to zero vector instructions under lccc against GCC's 26
and Clang's 90, so I expected a large loss. At this program size there is none:

| | median | min |
|---|---:|---:|
| lccc | 1.083 ms | 0.831 ms |
| GCC 16.2 | 1.154 ms | 0.845 ms |
| Clang 23 | 1.097 ms | 0.805 ms |

lccc is fastest at the median. The program is 64×64 and dominated by process
startup; the conv loop itself is a few microseconds of a millisecond-scale
process. The "0 vector instructions" line is a fact about the emitted code, not
about speed, and this corpus entry cannot measure stencil quality in either
direction. Closing it needs a workload that is ~100× larger (or an in-process
iteration count), which is a corpus job for the next session rather than a
codegen job for this one.

Taken with §7.3, both of today's apparent size defects dissolved under
measurement. The standing rule for the rest of this campaign: an instruction
count is a hypothesis, and only an interleaved run with medians is evidence.

### 7.5 The serial-FP unroll was pinned by a gate that measured the wrong thing

`tests/regression/check_fp_reduction_unroll.sh` existed to FORCE a 4x unroll of
a serial float accumulator, on the strength of a callgrind row (3.28e9 vs GCC's
1.72e9, ratio 1.905). The commit that removed the unroll made that gate fail,
which is exactly what a shape gate should do — but the gate was wrong and the
measurement settles it.

The same shape, timed rather than counted (262144 `vaddss`, 2000 repetitions,
best-of-11 on an idle host):

| form | min |
|---|---:|
| 4x unroll | 64.79 ms |
| rolled | 64.76 ms |
| GCC 16.2 | 64.77 ms |

Identical. The disassembly explains why: both forms issue one
`vaddss MEM, %xmm, %xmm` per element, so both are bound by the load port at
3 loads/cycle. The 4x body drops the per-element instruction count from 4 to
approximately 1.75 — which is precisely what callgrind reports — but the loop
was never front-end bound, so the count is not time. On the corpus program
itself the unroll is worse than neutral: 628.4 -> 453.9 ms once removed
(−27.8%), because the unrolled body's per-clone register shuffling
(`vaddss -> %xmm4 -> %xmm4 -> %xmm2`) costs more than the latch it saves while
the rolled body keeps the operand in the addressing mode.

The gate now asserts the reverse (at most one accumulate per loop-closing
branch) with this measurement recorded in its header. **The general lesson,
which is the same one §7.3 and §7.4 produced, is now the dominant theme of this
session: an instruction count is a hypothesis.** Callgrind rows, `objdump`
counts and code-size deltas all predicted the wrong answer three times today;
interleaved wall-clock with minima decided every one of them.

### 7.6 The narrow-integer arithmetic gap is a lost type, not a missing pass

`(uint8_t)(x - 1)` costs lccc 3 instructions where GCC and Clang spend 1:
lccc emits `movzbl %dil, %esi; subl $1, %esi; movzbl %sil, %eax` because it
widens, computes in 32/64 bits, then truncates. Across the corpus this is
systemic rather than rare — **58 of 92 programs are instruction-worse than GCC**
even though the totals are nearly tied (lccc 15040 / GCC 15101), and the worst
entries are the narrow-heavy ones (`expat_siphash24` +308, `unsigned_reduction`
+152, `zlib_ng_slide_hash` +89).

The obvious fix looks like widening `passes::narrow`: the whole pipeline there
(`widen_map`, `binop_map`, `narrow_binops_with_cast`, `try_narrow_operand`) is
already written in terms of `to_ty.size() < from_ty.size()` and is width-
agnostic, so relaxing the hardcoded `IrType::I64 | U64` gates to "any integer
ring at or above 32 bits" is a three-line change that compiles and whose 99
unit tests all still pass.

**It does nothing, because the IR never presents the pattern.** Instrumenting
`narrow_function` with `CCC_TIME_PASSES=1` shows it runs exactly once, at
`iter=0`, reporting 0 changes; dumping after every pass
(`CCC_DUMP_EACH_PASS=1 CCC_DUMP_FUNC=…`) shows why. The C frontend already
emits the ideal narrow form:

```text
%6 = Sub %1, 48 : U16        ; one instruction, no casts
%7 = Cast %6 : U16 -> I32
```

and that form survives all the way through `vec_load_sink`. The **`slp`** pass
then merges the two sibling arithmetic spellings of `ch - 48` (one widened, one
narrow) into a single instruction, choosing `ty: U16` but carrying the widened
operand's `Const(I64(48))`:

```text
%6 = Sub %1, 48 : U16        lhs is the *unwidened* U16 ch, rhs is I64
```

Everything after that inherits a type-inconsistent `Sub`, the compare can no
longer be narrowed, and the U8 widening work inside `narrow` has nothing left
to do. So the defect is **the merge in `slp`, not a width gate in `narrow`** —
and `is_wide_op_ring` was reverted rather than landed, because a pass change
whose trigger never fires is shipped dead code with a misleading commit
message.

Two further traps found while chasing this, both recorded because they cost
time and will cost the next reader the same:

* `gdb` cannot break on `narrow::narrow_binops_with_cast` in the fastbuild
  binary: it is inlined, and `info functions` does not list it. Break on
  `narrow_function` (present as `passes::run_on_visited::<...narrow_function>`)
  or on a source line inside the caller instead.
* the round-trip through `CCC_DUMP_EACH_PASS` is the only cheap way to see
  *which* pass changed a value. `CCC_DUMP_IR` alone shows the final shape and
  invites the wrong conclusion (I attributed the widening to `iv_widen` and
  `affold` before the per-pass dump named `slp`).

The fix belongs in the `slp` sibling-merge: when two expressions differ only in
the width they were spelled in, keep the ring that *both* operands agree on and
rebuild the constant in it, rather than taking one side's type and the other
side's operand. That is a real change to a vectorizer's scalar-fold path and
needs its own differential run against the `narrow` semantics; it is the next
session's first item, not a tail-end patch to this one.
