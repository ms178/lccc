# Generated-code performance backlog

Keep unimplemented opportunities here only when a reproducible workload or
assembly witness exists. Move completed work to its change review with measured
results; do not turn unmeasured expectations into claims.

## Claim-parking experiment — attempted, REVERTED (red-team finding)

`compute_vector_park_values` + produce-side bank claims (`vec_park_result`
in `avx_store_dest_from`) was implemented and reverted: in multi-mask
chains (conjunction masks, 3-arm selects) the produce-side parks collided
with the maskmov emitters' consumer-side `maskmov_free_vec_reg` parks --
banks got double-claimed, live claims evicted mid-chain, and masked loads
read zero-fill masks (`out=0` where the false arm should load). Root
cause class = the documented stale-claim hazard: claim sources must be
coordinated with the consumer-park bank allocator, not bolted on
independently. Redesign requirements before any re-attempt: (1) one
bank-claim authority (no double-parking producers), (2) evict-by-ownership
only, (3) fail-closed home fallback on every miss, (4) multi-mask chain
tests green before enable. Verified-safe wins retained instead: the
blendv claim-preserving entry flush (`6d0764a52`) and the driver
relatedness fix (`02aa7245d`, kills the dead home stores: k_param 8->6
vmovdqu with all codegen contracts holding).

## Vector-returning C inline functions in the intrinsic headers: 10x on hot loops

**Measured, not estimated.** A 256-bit FIR kernel (`acc = _mm256_fmsub_ps(a, k, acc)`
and `_mm256_fnmadd_ps` over 64 KiB, 400 rounds, `-O2 -mavx2 -mfma`) runs in
**23.5 ms** when `_mm256_fmsub_ps`/`_mm256_fnmadd_ps` are C `static __inline__`
functions and in **2.3 ms** when they are macros over the native helpers — a
10.2x difference with identical output (`sum -1634931.500000` in both, three
runs each).

The instruction diff is the whole story. The function form, once inlined,
materialises its `__m256` return value in memory and copies it back:

    vfmsub132ps 368(%rsp), %ymm1, %ymm0
    vmovups %ymm0, 568(%rsp)          ; aggregate return lands in a stack slot
    leaq 600(%rsp), %rdi              ; ... and is copied again, 16 bytes at a time
    vmovdqu (%rsi), %xmm0
    vmovdqu %xmm0, (%rdi)
    vmovdqu 16(%rsi), %xmm0
    vmovdqu %xmm0, 16(%rdi)

The macro form keeps the result in `%ymm`:

    vmovups (%r8), %ymm0
    vmovups 32(%r8), %ymm14
    vfmsub132ps 176(%rsp), %ymm4, %ymm0
    vfnmadd132ps 176(%rsp), %ymm5, %ymm0

**Status.** `include/lcccsimd.h` already uses the macro form everywhere, and
the FMA3 family, the AVX-256 bitwise family and the 256/512-bit load/store
family have been converted. **140 vector-returning `static __inline__`
functions remain** in `include/avxintrin.h` (39), `include/avx2intrin.h` (84)
and `include/avx512fintrin.h` (17); each needs a registered native helper
before it can be converted, so the conversion is a per-family change with a
per-family gate (`check_fma3_family.sh`, `check_avx256_float_bitwise.sh`,
`check_wide_load_store.sh` are the pattern). Until then, any of them used in a
loop pays the aggregate round trip above.

## 512-bit vector values are memory-resident: no zmm register class

Every AVX-512 operation spills its operands to 64-byte-aligned stack slots and
reloads them: measured `_mm512_fmadd_pd` is **38 instructions** (three argument
spills, three reloads, one `vfmadd132pd`, a store of the result, two 16-byte
copies and a reload) where gcc-16 emits one. A 4-line AVX-512 kernel with a
`_mm512_loadu_ps`/`fmsub`/`storeu_ps` loop body compiles to a 728-byte frame
with a spill/reload pair per operation.

The IR has no vector types at all (`IrType` stops at `I128`), so a 512-bit
value can only live in an alloca; the 256-bit path avoids the round trip with
the `pending_vec_store`/deferred-result machinery, which covers `ymm` but not
`zmm`. Giving `zmm` the same treatment (or a real vector register class) is the
single largest AVX-512 opportunity in the tree and is **not** attempted here:
it changes register allocation, the call ABI and the whole 512-bit emit path
at once. The load/store and FMA spellings added in this tree are already in
their final form — they will become single instructions automatically once the
values stop being memory-resident.

## Split-latch diamond coalescing: shape implemented, reachability open

`phi_update_region` admits the load-before-if/latch-copy diamond
`source -> {middle, copy}` with exact predecessor and successor counts. Full
diamonds and arbitrary multi-arm regions remain rejected; this is not
permission for broader coalescing or IV replacement.

**Reachability is measured, not assumed.** The latch copy is a rename of an
already-available value, so the current pipeline schedules it into the same
block as its source definition. Every C shape probed (store arm, call arm,
two-way merge) produced `source block == copy block` and took the pre-existing
same-block path. The diamond is therefore covered by unit tests that build the
CFG directly and by no execution fixture, and **no runtime gain is claimed for
it in this tree**.

The originating review reports S81/S80 **0.9774543992** (CI95
[0.9719785956, 0.9790335418]) and S81/GCC **0.8503659416** (CI95
[0.8418807346, 0.8571916937]) over 11 output-checked batched rounds, with one
move removed per hash insert. Those numbers come from a pipeline that emitted
the shape and are **not reproduced here**; treat them as the source review's
evidence, not as a property of this commit.

## Unsigned saturating subtract: scalar work closed, extensions still proof-gated

The exact late scalar matcher, x86-64 CMOV lowering, baseline-i686
SBB/NOT/AND lowering, and secondary-cache correctness fix are implemented.
The [S62–S70 review](../engineering/FOLLOWUP-2026-10-29-saturating-sub.md)
contains the legality argument, negative controls, and complete receipts.
On the final rebased compiler, same-compiler `satsub` on/off measurement of
`zlib_ng_slide_hash` gives median ratios **0.9010041577** for scalar x86-64
(31 paired process rounds) and **0.6766923942** for i686 (21 rounds), with
stdout checked in every run. Callgrind Ir ratios are 0.8953274073 and
0.8941186746 respectively; these simulated counts are not PMU or timing data.

This is not an open request to broaden the pattern indiscriminately:

- New compare/subtract/select forms still need exact operand identity,
  single-use rules, and the signed/narrow nonnegative-domain proof.
- SSE2 and AVX2 objects for this workload are byte-identical with the late
  scalar pass on/off. Do not manufacture a timing result from identical
  binaries; a new vector-tail workload is required for further work there.
- Packed saturation remains x86-64/U16. Do not open i686 packed lowering by
  merely widening a gate, and do not restore the slower x86-64 mask chain.
- Other generic RCX-staging emitters require individual cache-lifetime audits
  and direct regressions, not a mass edit based on textual similarity.

The historical whole-candidate S66 table and the explanation of which packed
parts are now upstream are kept in the review rather than reused as claims
about only the remaining scalar patch.

## Remaining gaps after the fresh worst-ten investigation

[The 56-workload screen and 31-round follow-up](../engineering/evidence/worst-ten-runtime-2026-10-25/README.md)
measure real nbody/hot-loop gains, but do not close the other eight gaps. Retain
canonical sources, sizes and flags; preserve a before compiler; use randomized
paired timings, output checks and bounded Callgrind. Never attribute a timing
fluctuation in a byte-identical executable to optimization.

- **gzip_longest_match / byte_load_reassembly:** final LCCC/Clang ratios
  1.3225 / 1.2588. Baseline bounded Ir ratios are 1.5459 / 2.1439. Investigate
  redundant address/extract/extension work and allocator traffic using emitted
  loop assembly. gzip's helper is already inlined; byte-load induction already
  widened. Acceptance: a generic sound lowering change, negative width/alias
  witnesses, native paired gain and no full-corpus codegen regression.
- **SE2 baseline vector load folding is AVX2-gated (open, highest value):**
  the VLFOLD consumer in `emit_sse_binary_128` sits behind `if
  self.avx2_enabled`, so at the SSE2 baseline — the configuration the
  benchmark report compiles with — every single-use 128-bit load is
  materialised. `matmul` emits `movupd (%rdx,%r10),%xmm2 ; addpd
  %xmm2,%xmm0` (2 instructions) where gcc-16 emits `addpd (%rdx,%rax),
  %xmm0` (1); the `ax` shape is 5 instructions per vector pair versus
  gcc's 4. Blocker to shipping it: the elided load's own RA home is reused
  as the destination's home, so the fold needs that reservation released
  (or the consumer re-homed consistently with `reg_assignments`) before a
  folded `op MEM, %reg` can be emitted without a miscompile.
- **Scaled induction variables are not strength-reduced:** `matmul`'s
  hottest loop recomputes `movq %r11,%r10 ; shlq $5,%r10` every iteration
  (2 of ~12 uops) instead of stepping a byte pointer as gcc does.
- **A loop-carried scan index is spilled:** `glibc_strstr`'s inner
  character scan reloads `j` from the frame every iteration (`movq
  16(%rsp),%r8`) where gcc keeps it in a register — allocator family, not
  a vector issue.
- **A load is not placed adjacent to its consumer, so it cannot fold:**
  `linux_find_bit` emits `movq (%rdi,%r10,8),%r14 ; notq %r8 ; andq
  %r14,%r8` versus gcc's folded `andq (%rdi,%rdx,8),%rcx`; rewriting the
  consumer in place needs an alias-safe justification for the intervening
  store-free region.
- **AMD Zen vector register moves (vendor asymmetry in the cost model):**
  SOLVED for the emitter, OPEN for the model's reach. Intel eliminates XMM
  register moves at rename, so the legacy SSE2 lane emitter used to stage
  every binary vector op through `%xmm0` (`movdqa` in, op, `movdqa` out to
  the destination's home) — harmless on Xeon, 2.26x on EPYC 9V45 for
  `chacha20_block`, because Zen does not eliminate vector moves and the
  copies sit on the ARX recurrence. The emitter now loads args[0] into the
  destination's home and destroys it there (same shape as the VEX.128
  path), ISA-feature-gated, no vendor dispatch: `chacha20_block` core
  195 -> 189 instructions, `movdqa` 15 -> 9, loop body 61 -> 55, local
  265 -> 257 ms against gcc-16's 290 ms. `scripts/loop_latency.py` gained
  `--move-latency` (0 = Intel, 1 = Zen) and
  `tests/regression/check_arx_frame_latency.sh` pins both price lists
  (32/38, 28/28, 24/24 for x86-64 / v3 / v4) so a staging copy cannot come
  back unnoticed. Residual, measured not guessed: with the copies gone the
  SSE2 lane form's Zen-priced recurrence is 38 cycles/double round against
  Intel's 32, and the remaining 6 copies are the unavoidable pre-shift
  copies of the `pslld`/`psrld`/`por` rotate triples (one per nontrivial
  rotate). GCC's scalar form is ~24-30 cycles per double round on a wide
  Zen core, so at the SSE2 baseline the lane form cannot win on EPYC by
  instruction selection alone; the only remaining lever is a
  register-resident scalar ARX form, which needs the allocator to keep 16
  live 32-bit values in GPRs instead of spilling them all (today the
  scalar form is 355 ms local versus 257 ms for the lane form). Do not
  ship that without the allocator work: the measured regressions are in
  session notes, and `-march=x86-64-v3`/`v4` already emit the optimal
  copy-free lane loop (28/24 cycles), which is what the CI benchmark
  report compiles with.
  Follow-up landed: the commutative **dying-operand form**
  (`emit_sse_dying_operand_form`) emits `op %live, %dying` when an
  operand dies at the instruction (`vector_dying_values`: read once, in the
  block that defines it -- a use count of one also names the hoisted
  broadcast, whose home every iteration reads) instead of
  copying the live operand into scratch, which removed the per-iteration
  `movdqa` of the loop-invariant broadcast in every SLP-vectorized FP
  loop (`ax`: 6 -> 5 instructions per vector pair; `matmul`, `nbody`,
  `f32_sse1_map`, `fp32/fp64_product_map` are the affected family).
- **expat_xml_scan / chacha20_block:** 1.2569 / 1.1947 versus Clang. Separate
  loop instructions, register pressure and scheduling; chacha's baseline
  simulated Ir is already lower than Clang, so count reduction is not enough.
  No fast-math/undefined-behavior assumptions or benchmark-name special cases.
- **switch_dispatch / sqlite_varint / llvm_scalar_facts / binary_trees:**
  1.1664 / 1.1167 / 1.0946 / 1.0806 versus GCC. Start from retained profiles;
  establish a specific legal IR/assembly witness before changing global
  heuristics. Preserve switch and pointer/provenance correctness boundaries.
- **nbody / hot_web_loop:** remaining Clang gaps 1.0484 / 1.1013. The scalar
  SQRT and placement fixes are implemented, not open tasks. Further LICM needs
  must-execute/zero-trip/alias proofs. A wider stack-veto relaxation needs
  stronger spill evidence and broad corpus protection. Return-copy/widened-IV
  variants were measured without a convincing win; do not replay them blindly.

## Population-count and CRC follow-through

The population-count loop recognizer and range-aware CRC index lowering are
implemented. Their legality contracts and regression commands are recorded in
[the optimization review](POPCOUNT-CRC-REVIEW.md). Remaining performance work
must distinguish code shape from measured runtime:

- Measure sparse, dense, and zero population-count workloads separately, with
  explicit target features and tuning. A native instruction removes the
  per-set-bit loop, but does not by itself establish an end-to-end speedup.
- Compare CRC witnesses using identical inputs and flags; retain the emitted
  assembly, compiler identities, text sizes, and timing distributions. Relevant
  workloads are `tests/benchmark/programs/gzip_crc32.c` and
  `tests/benchmark/programs/crc32_nibble_hot.c`.
- Keep the established exploratory block-layout policy at `-O1` unless a
  separately measured compile-time/code-size tradeoff justifies changing it.

## Block placement priced from the CFG (round 2)

`layout_branch_cost` now prices the block permutation from the CFG and is gated
by a spill-traffic band; measured in
[round 2](FOLLOWUP-2026-10-22-round2-layout-branch-cost.md) at −18.0 % on
`hash_table`, −16.1 % on `linux_rbtree` and geomean 0.9947 over 67 programs.
The remaining corpus work is inventoried there with per-item asm witnesses:

1. Load-operand commutation in commutative ALU selection (`linux_find_bit`,
   round-1 headroom 3.9 %). `load_op_fuse.rs` folds a load into an ALU only when
   the load feeds the *source*; `a[i] & ~b[i]` selects `a[i]` as the destination,
   so the fold never fires and the loop carries one extra `mov`. Swapping the
   operands does not help — the destination register is already `a[i]`'s home, so
   the fix has to be a destination hint or a `not`-into-destination pattern.
2. Switch lowering for constant results: value table (gcc) instead of a jump
   table plus callee-saves (`pushq %rbx`). `switch_dispatch.c` is 1.0000 today,
   so this must be measured as *latency*, not throughput, before it is claimed.
3. Affine loop-PRE for `IV + k` / `IV + k + 1` (`spectral_norm`, 13 %).
4. Scalar loop unrolling before `spectral_norm`/`mandelbrot`/`fannkuch` are
   worth touching at all.

Two items are recorded as **closed**, so they are not re-litigated:
`sdiv`-by-constant already emits a 64-bit magic multiply with a `sar` and is
within noise of gcc in `i686_alu_chains` (`sdr7` 4.39 vs 4.43 ns); and the
`byte_load_reassembly` hot loop *does* fold its byte loads — the residual 20 %
is gcc's SSE2 vectorisation of the 32-byte block, not load reassembly.

## LLVM missed-optimization campaign: what batch 2 fixed, and what it exposed

Batch 2 (forwarding-phi copy coalescing, 32-bit accumulator round trips) is
recorded in [its follow-up](FOLLOWUP-2026-10-22-llvm-batch2.md). Measured with
a kill switch over the 67-program corpus: geomean 0.9757, with `linux_rbtree`
0.839, `arith_loop` 0.880 and `hot_web_loop` 0.953.

New items, each with a witness, on top of the list above:

1. **`expat_xml_scan` +5.9 % (46.5 → 49.3 ms)** caused by the phi fold changing
   the rotation the scan loop gets; it carries one extra bounds compare. This
   is the first thing to fix, not a tolerable cost.
2. **Loop-carried copy coalescing in the register allocator.** After the IR hop
   is gone, `hot_web_loop`'s arms still copy results into the phi homes instead
   of computing into them (`movq %r9,%rbp` after a `leaq`), because the source
   and destination ranges of a loop-carried copy are allocated separately. That
   is 4 of the 24 instructions left against gcc's 17.
3. **Scaled-LEA composition**: `leaq 0(,%r14,8),%r9` + `leaq (%r8,%r9,1),%rdi`
   → `leaq (%r8,%r14,8),%rdi`. One corpus site, inside `hot_web_loop`'s hot
   loop.
4. **`andl $255, %r10` self-mask** where gcc emits `testb %al,%al`
   (`fold_copy_and_mask_into_movz` handles the `movl`+`andl` pair, not the
   in-place mask).

Status 2026-10-25 (read from source; no runtime claim):

* Item 3 is **closed**.  `fold_scaled_index_temp_into_mem`
  (`src/backend/x86/codegen/peephole/passes/relay_and_lea.rs`) composes a
  scaled-index temporary into a `lea` consumer as one `(%B,%I,s)` address —
  the `leaq 0(,%r14,8),%r9` + `leaq (%r8,%r9,1),%rdi` shape — through the same
  `compose_sib` every LEA fold uses, and declines when the composition would
  need a displacement (the 3-component slow LEA).  The unit
  `lea_chain_with_index_producer_composes_not_concatenates` pins that it never
  concatenates into the unencodable two-index form.  Do not re-open it; the
  remaining `hot_web_loop` work is the loop-carried copies below.
* The measured levers that are actually left are the allocator-side ones in
  [`FOLLOWUP-2026-10-23-remaining-codegen-gap.md`](FOLLOWUP-2026-10-23-remaining-codegen-gap.md):
  cross-web zero-extending copy coalescing (76 % of `zstd_count`'s instruction
  gap), the loop-carried spill, and re-homing the `%cl` shift count into `%rcx`
  instead of copying into it.  All three are interference/coalescing work in
  `src/backend/regalloc.rs`; none is a peephole, and the document's "what this
  rules out" section explains why more peephole copies cannot substitute.

Status 2026-12-08 (read from source and measured; see
[`engineering/SAME-WIDTH-COMPARE-2026-12-08.md`](../engineering/SAME-WIDTH-COMPARE-2026-12-08.md)):

* The `utf8_tgt` byte-width compare is **open**. A simplifier rule that strips
  the same-width cast under a compare was tried twice and rejected: it breaks
  the same-width signedness census (17 guard casts), the `link_failure` range
  fact (`path_range_var_minus_one_uintmax.c`), and CI. The `movsbl` remains;
  the count is 6 against Clang 23.1.7's 5.
* The optimized VLA analysis had a latent unsoundness (an unsigned predicate on
  a signed producer). It is fixed and covered by an exhaustive 8-bit sweep;
  the x86 VLA parity gate is 1,872 checks with 0 mismatches.

## Callgrind re-baseline after the sibling-call conversion (TODO-9 + TODO-3)

`scripts/callgrind_ab.py`, simulated Ir (not wall-clock), correctness-gated on
identical stdout, 2026-10-23, fastbuild binaries on this host. Both arms of
the sibling-call A/B used the SAME compiler binary, differing only by
`CCC_NO_SIBCALL` (the conversion on vs off):

* **Sibling-call conversion (on/off): neutral-to-positive, never slower.**
  Geomean 0.9999985 over the fast corpus; every arm at or below 1.00000;
  `glibc_memcmp` 0.99995. Output byte-identical on every program. The
  conversion's benefit class (wrapper/forwarder code) is thin in the fast
  corpus; the §5.3 shape evidence (dmin2: call/ret pair + return-address
  traffic removed, gcc-16.2 parity on the emitted shape) carries the claim.
* **lccc vs gcc-16.2 standing (same run, second A/B):** instruction parity on
  `gzip_crc32` (1.00000) and `qsort` (1.00032); ahead on `sha256_transform`
  (0.95), `tce_sum` (1.00), `struct_copy`/`bitops`/`double_reduction`
  (0.73–0.75), `chacha20_block` (0.62); behind on `ring_fifo` (2.49),
  `binary_search` (1.40), `switch_dispatch` (1.28), `linux_rbtree` (1.27),
  `loop_patterns` (1.32), `zstd_count` (1.17), `linux_find_bit` (1.18).
  The two 0.00013 rows (`ackermann`, `constant_recursion`) are the IPA
  devirt/constprop machinery eliminating recursion GCC keeps: 1.0e9 vs
  1.3e5 Ir. Those are real effects of the invariant-callback pass, not
  measurement artifacts — the same binaries' stdout gates the comparison.
  Remaining-gap ownership: regalloc/callocation quality (the §5.1
  post-TODO-2 residuals), not call shape.

## x86 SIMD: measured gaps

Context and contracts: `x86-isa-permissions-and-simd-abi.md`. Ir figures
are Callgrind counts (modeled, not hardware).

* **i686 GNU vector arithmetic is scalarized.** `driver/pipeline.rs` sets
  the vector-lowering width to 0 for non-x86-64, and the i686 backend
  implements about 12 of the roughly 202 `Vec*` families. Add-instruction
  counts at `-O2 -mavx2`, m32 vs m64: char32B 173/5, short32B 93/5,
  int32B 53/5, ll32B 65/5, int16B 33/4, ll16B 37/4, float32B 81/5,
  double32B 45/5. GCC needs 3 at m32. The fix is porting the families,
  ideally by sharing the x86-64 emitters. Opening the gate first would
  miscompile.
* **i686 vector arguments** are copied through memory more than once, and
  the i686 sret path copies with `rep movsb`. Both create store-forwarding
  stalls on wide values.
* **MMX on x86-64** (`_mm_add_pi16` and friends) is lowered through scalar
  code instead of one SSE2 instruction on the low half of an XMM register.
  The F2 `movq` round trip and the redundant `movl %edi,%edi` zero-extension
  are part of the same work.
* **MMX API gaps:** the `_m_*` aliases, `_mm_s*_pi*` shifts,
  `_mm_setr_pi8`, the SSE2 `_si64` forms and the SSSE3 `_pi` forms are not
  provided yet.
* **Ir gaps to GCC 16.2:** reduction_vecreg 3278 vs 1721, popcount 5801
  vs 4728, nbody 3385 vs 2965, switch_dispatch 978 vs 766, zstd
  `double_fast` 2823.5 vs 2686.2.
* **i686 aggregate/32-byte stack ABI (fixed).** The vector-extension m32
  differential now runs with no ABI exclusions. GCC 16.2 `-m32` honours the
  natural alignment of a stack record whose type contains a GNU vector
  (`struct { v16i; int; }` at `ebp+24`, `struct { v32f; }` at `ebp+40`),
  while an explicitly `aligned(N)` or ordinary record stays 4-granular.
  `Lowerer::i386_gnu_vector_memory_classes` emits the same
  `[Memory, NoClass]` marker used by raw vectors for exactly
  `contains_gnu_vector && !has_user_align`, after the SysV register-carrier
  check so XMM-passed 32/64-byte vectors are untouched. The caller, the
  callee prologue and `va_arg` share `i386_gnu_vector_stack_align`.
* **SSE2-baseline vector value reuse (hot-instruction evidence,
  2026-10-30).** `hotdiff --bench double_reduction` attributes the 1.104 Ir
  ratio to the legacy (non-VEX) path re-reading images from slots per use:
  `movdqu +167,772,160`, `pshufd +134,217,728` versus GCC 16.2 (which folds
  the multi-use loads into `pmuludq`-mem and selects odd lanes with
  `psrlq`+`punpckldq`).  `zlib_ng_adler32` (1.036) attributes to the byte
  loop's structure: `lea +39,852,227`, `mov +12,776,255`, `sub +12,582,921`
  — its 8x-unrolled body computes the a/b chains through `lea`+register
  moves where GCC uses straight `addl` chains with one branch per 8 bytes.
  Both are register/callocation quality (the §5.1 ownership note), measured
  with `scripts/hotdiff.py`; fix candidates: legacy-path value caching for
  the SSE2 emitter and lea→add/mov fusion in the unrolled byte loop.
* **Unsigned-exit reductions** (`for (size_t i...) s += x[i]`) stay scalar
  under the Slt/Sgt restriction of the reduction recognizer. A census of 74
  benchmark programs at `-O2` and `-O3 -march=x86-64-v3` found no
  occurrence, so the restriction stays.
* **Loop-carried global accumulator round trip (measured 2026-11-14).**
  `sqlite_vdbe_serial` is the corpus's largest LCCC/GCC gap (paired median
  1.386, CI [1.385, 1.774]).  Callgrind on a `PASSES=1` build of the same
  source attributes it exactly: 2,401,890 Ir for LCCC against 1,820,281 for
  GCC 16.2 (+32 %), of which `scan_all_records` is +283 k and `main` +20 k.
  The extra work is the FNV byte-mixing loop, which the C source writes as
  `content = (content ^ b) * 1099511628211` on a file-scope `uint64_t`:

  ```text
      ; LCCC, 12 instructions per byte           ; GCC, 6 per byte
      mov  content(%rip), %rdx                     movzbl (%rdx), %esi
      mov  0x28(%rsp), %rax                        add    $1, %rdx
      movzbl (%rax,%rsi,1), %eax                   xor    %rsi, %rax
      xor  %rax, %rdx                              imul   %rbp, %rax
      mov  %rdx, %rax                              cmp    %rdx, %r8
      movabs $0x100000001b3, %rcx                  jne    .L
      imul %rcx, %rax
      mov  %rax, content(%rip)
      add  $1, %esi
      mov  0x30(%rsp), %eax
      cmp  %eax, %esi
      jb   .L
  ```

  Nothing in that loop aliases `content` (no call, no pointer store), so three
  of the twelve are avoidable: the global's per-iteration load and store, and
  the `movabs` that re-materialises the FNV prime because `imul` cannot take a
  64-bit immediate.  The loop bound and the byte pointer are also re-read from
  the frame every iteration.  This is register promotion of a loop-carried
  memory location plus loop-invariant rematerialisation — the same defect
  class the vector work fixed with `pending_vec_store`, one level down.  The
  fix belongs in the loop optimiser (promote a non-address-taken global whose
  loop body holds no calls or pointer stores into a virtual register, store it
  on exit) and is worth ~6 % of that benchmark per removed instruction group.
* **`test %R, %R` after a logical op: investigated, not worth a pass
  (measured 2026-11-14).** The code generator turns `if (x & m)` into
  `andq …; testq %r8, %r8; je …`, where one instruction would do: `and`
  already clears CF/OF and sets ZF/SF/PF from the result, so `test` is
  redundant whenever nothing flag-writing sits in between.  A
  `fold_redundant_self_test` peephole was written and unit-tested against the
  exact rules (same register token, same width, no label, no flag writer, no
  intervening write, `writes_family` for partial writes), and an
  `-O2 -march=native` sweep of all 89 corpus programs found 7 such sites: 2
  adjacent (the pass folded them, 2 instructions total) and 5 separated by a
  label or by a loop increment, which no local peephole may cross — deleting
  the test across an `addq` would leave the branch reading the increment's
  flags, and folding across a label would run the fold on paths where the
  producer never executed.  Two instructions of 89 programs is below the noise
  floor of every benchmark, so the pass was dropped rather than shipped as
  unmeasured code.  The real prize in that shape is block layout: sinking the
  loop increment below the branch (as GCC does) makes the test adjacent, and
  then the existing compare-and-branch fusion removes it for free.  Worth
  revisiting together with the increment sinking, not on its own.

## Condstore map (guarded masked-store loops) — residual levers

After the post-audit rework (see `FOLLOWUP-2026-12-10-PR1265.md` item 3
red-team section) the guarded map loop is `vcmpltps` + plain value load +
one `vmaskmovps` store, 4.66 ms vs gcc-16's 1.88 ms on the 8192-float
min-of-5 x2000 bench. Remaining levers, in order of expected win:

1. **Guard-mask home round trip.**  The guard mask is multi-use (cmp feeds
   the store; and the load in unprovable-stream kernels), so
   `compute_vector_defer_values` rejects scratch deferral ("an
   intervening instruction may clobber the scratch" — correctly: the
   value load's generic lowering owns the scratch pair) and the mask pays
   a home write + reload per iteration.  The read-back is a same-address
   store->load forwarding chain.  Fix shape: a cache-aware-consumer /
   negotiated-scratch extension of the defer whitelist for the
   `MaskStore*` family (their emitters resolve operands through the
   register cache first), or a second scratch descriptor slot in
   `backend::state` so mask and value can both be described.
2. **Memory-source guard compare.**  Fold the guard stream load into the
   `vcmpltps` memory operand (gcc emits `vcmpltps fb(%rax), ...` — one
   instruction where we emit a load + register compare).  This is the
   SE2 load-folding family (`vfmadd` already has memory-source forms).
3. **All-false early-out.**  gcc inserts `vptest %ymm0,%ymm0; je` and
   skips the value load + masked store for dead vector groups.  Needs a
   branch inside the packed body — a structural change to the
   branchless-body design, worth it only for very sparse guards.

## i686: the accumulator is `%eax` and the allocator's pool never contains it

Measured after the commutative operand-order work (PR #1277), `-m32 -O2`,
LCCC against GCC 16.2, six two-operand functions:

| function | LCCC | GCC | shape |
|---|---|---|---|
| `u32 m2(u32 x,u32 y) { return x*y; }` | 4 | 4 | parity |
| `u32 bd(u32 x,u32 y) { return x&y; }` | 4 | 4 | parity |
| `u32 cp(u32 x,u32 y) { return x<y; }` | 6 | 6 | parity |
| `u32 m3(u32 x,u32 y) { u32 t=x+1u; return t*y; }` | 6 | 5 | `movl 8(%esp),%eax` |
| `u32 sq(u32 x) { return x*x; }` | 5 | 4 | `movl %edx,%eax` |
| `u32 m5(u32 x,u32 y,u32 z) { u32 t=x+y; return t*z; }` | 9 | 5 | `pushl %ebx` |
| `u32 md(u32 x,u32 y,u32 z) { return x*y+z; }` | 9 | 5 | `pushl %ebx` |

All four gaps are one defect with two faces.

**Face one — the redundant accumulator copy (`m3`, `sq`).** `i686/codegen/alu.rs`
begins the general binary path with `self.operand_to_eax(lhs)`, which always
emits a move when `lhs`'s home is not `%eax`. It cannot be `%eax`: the i686
allocator's pool is callee-saved only (`I686_CALLEE_SAVED` = `%ebx`,`%esi`,
`%edi`, plus `%ebp` under `-fomit-frame-pointer`) and `%eax` is not in it. GCC
takes `x*x` in the accumulator directly (`movl 4(%esp),%eax; imull %eax,%eax`)
because the value it must keep for the second read and the accumulator are the
same register. Here the value is homed in `%edx` (the leaf caller-saved home)
and then copied into `%eax`, and `%edx` is what the multiply reads. Note that
`CCC_NO_I686_ACCUM_NOHOME=1` makes `sq` into `movl 4(%esp),%edx; imull
%edx,%edx; movl %edx,%eax` — still one move, just at the other end, so the
policy is not the lever. No `RaConfig` switch changes the shape
(`NO_LEAF_CALLER_HOME`, `NO_LEAF_PARAM_GPR`, `NO_MULACC`, `NO_COALESCE`,
`NO_HOT_LOOP`, `NO_IPA_RA` all leave it identical).

**Face two — the `%ebx` push (`m5`, `md`).** A parameter live across a call-free
intermediate has no caller-saved home to take, so it lands in a callee-saved
register and the body pays `pushl %ebx`/`popl %ebx` plus a materialisation of
every parameter. GCC reads parameters straight from the incoming stack slots
(`addl 4(%esp),%eax`, `imull 12(%esp),%eax`, zero frame).

**The safe increment, whichever face is attacked first:** make the accumulator
itself an allocatable home for a value whose only uses are the accumulator
operations, so `%eax` is chosen at allocation time instead of copied into at
emit time. That is not expressible as a hint today — a hint only picks among
free registers in the existing pool — and a wrong version of it is the
`Mul { dest: lhs }`-class miscompile this codebase has already been burned by
(see the `phys_of` soundness entry in `engineering/DECISIONS.md`). It needs the
`home_write_state`-style proof: residency in `%eax` must be proven at the use,
not inferred from a map lookup. Until that exists, the shapes above are
recorded rather than approximated.

The `%ebx` push is the larger win (4 instructions on the worst case, 2×) and
the accumulator copy is the cheaper one to prove; attacking them out of order
is how the `movl` gets "fixed" into a `pushl`.

## i686: the dominant cost is callee-saved homes for single-use parameters

Measured on the regression corpus (`-m32 -O2`, 260 test sources, 3,118
functions), LCCC against GCC 16.2 on the same files:

| metric | LCCC | GCC 16.2 |
|---|---|---|
| instructions | 260,419 | 107,224 |
| per function | 83.5 | 38.4 |
| `movl` | 119,105 | 22,734 |
| `pushl` / `popl` | 11,540 / 9,009 | 14,432 / 3,696 |
| `%esp` frames | 11,420 | 1 |

The `movl` excess is the whole story, and it decomposes by operand pair:

| pair | count |
|---|---|
| reg → slot | 48,427 |
| slot → reg | 34,922 |
| reg → reg | 22,893 |

83,349 of the 119,105 `movl` are spill stores and reloads. Splitting the same
corpus into buckets by GCC's own function size shows the bias is NOT confined
to the huge synthetic `main` bodies in the test fixtures — it is present in
every bucket, so it is a per-function property:

| GCC function size | functions | LCCC | GCC | ratio |
|---|---|---|---|---|
| < 40 insns | 2,570 | 71,877 | 28,277 | 2.54 |
| 40–150 | 206 | 23,589 | 13,234 | 1.78 |
| 150–600 | 78 | 56,714 | 24,359 | 2.33 |
| ≥ 600 | 11 | 76,110 | 32,479 | 2.34 |

Restricting to the small bucket and ranking the per-mnemonic excess gives
`movl +14,934`, `pushl +5,439`, `popl +5,271`: roughly 2,700 unnecessary
callee-save pairs and their spill traffic.

### The mechanism, traced

`u32 p1(u32 a, u32 b, u32 c) { return a * b + c; }`

```
LCCC                                  GCC 16.2
pushl %ebx                            movl  8(%esp), %eax
movl 8(%esp), %edx                    imull 4(%esp), %eax
movl 12(%esp), %ebx                   addl  12(%esp), %eax
movl 16(%esp), %eax                   ret
imull %ebx, %edx
addl %edx, %eax
popl %ebx
ret
```

`CCC_DEBUG_RA_INTERVALS=1` and `CCC_DEBUG_HAZARDS=1` give the whole chain:

```
[HZ] fn=p1 pt=3 ECX-DIRTY "BinOp"
[HZ] fn=p1 pt=4 ECX-DIRTY "BinOp"
[RA-P2] fn=p1 reg=PhysReg(5) candidates=[3, 4, 5, 8]     ; %edx
[RA-P2] fn=p1 reg=PhysReg(4) candidates=[]               ; %ecx: no candidates
```

1. Both `BinOp`s are marked `%ecx`-dirty. The hazard model's `BinOp` arm is
   `(const_imm(rhs), true)` — `%ecx` is clean only when the right operand is
   an immediate. Every other right operand is assumed to be staged through
   `%ecx` by `operand_to_ecx`/`operand_to_cl`.
2. That leaves `%ecx` unusable, so the volatile pool is only `%edx`.
3. `%edx` takes `b` first (candidates are scanned in id order, and `b` is id
   3), then the multiply's product (id 8) reuses it. `a` is left over and
   takes `%ebx`, which is callee-saved, so the body pays `pushl`/`popl`.
4. GCC never gives `a` or `b` a register at all: both fold as memory
   operands (`imull 4(%esp), %eax`, `addl 12(%esp), %eax`).

### Where the fix belongs, and why it is not a hint

The `%ecx` hazard is correct for the ACCUMULATOR path, which really does stage
a non-immediate right operand through `%ecx`. It is too strong for the
DIRECT-to-home path (`emit_int_binop_into_home`), which reads a slot operand
as a memory operand with no register at all (`BinopLoc::Slot` →
`imull ${}, {}, %{}` / `op {mem}, %reg`). The two shapes need different
answers at the same IR instruction, and the hazard vector is keyed on the
instruction, not on which emitter consumes it. That mismatch is what makes a
single `%ecx` verdict wrong for one of them.

That is why no `RaConfig` switch and no hint fixes it: a hint only reorders
free registers inside the existing pool, and the value that needs `%ecx` is
being denied the register entirely, not out-ranked for it. The clean fix has
to make the hazard decision shape-aware — either
(a) teach the hazard collector to answer `%ecx`-clean for a `BinOp` whose
right operand has no register home and whose destination has a home different
from `%eax` (the direct path fires, no `%ecx` touched), with the conservative
answer retained whenever either condition fails, or
(b) make `collect_i686_single_use_params` deny only the volatile-capable
homes, so a single-use parameter keeps a slot; this was attempted with the
existing `never_materialized` hook and is WRONG because that hook denies every
home and pushes the whole body into stack slots (measured:
`subl $12,%esp` + 4 spill stores replaced a 5-instruction body).

(a) was implemented during this investigation and REVERTED: it cannot fire.
The refinement is evaluated inside the iterated (Phase 2h) loop, and by the
first round the right operand already HAS a `%edx` home, so the "rhs has no
home" premise is false. Making the premise "rhs has no home" is therefore
circular — the refinement would only ever confirm the conservative answer.
Any correct version has to be evaluated against the assignments that exist
BEFORE h homes the operand, i.e. in the first-pass collection
(`collect_i686_scratch_hazard_points_refined(.., None, ..)`), where no
assignments are available at all. That is why the shape cannot be fixed by
widening the hazard predicate and has to be fixed by not homing the operand.

(b) was also re-measured and is worse in a different way: excluding cold
single-use values from Phase 2c does remove the `pushl`/`popl` pair, but the
value then gets a fresh DEDICATED stack slot instead of the incoming argument
slot it already occupies, so `p1` turns into `subl $12,%esp` + three copies
(9 instructions) — the regression the earlier attempt recorded. The two
defects are separable and both must be fixed:

  (1) i686 has no "the incoming argument slot IS the home" concept. A
      parameter is either homed in a register or copied into a fresh stack
      slot; there is no way to say "leave it where the caller put it", which
      is exactly what GCC does for every parameter it does not keep in a
      register. This is the primary defect, and it is why a cold parameter
      could never have been left alone in the first place.
  (2) Only once (1) exists does excluding cold single-use values from Phase 2c
      become a win rather than a regression.

The existing analogue to copy is `aarch64_param_arrival_regs` /
`param_arrival_regs` above: a value that is already in a register at entry can
be declared to stay there, and the ParamRef then emits nothing. The i686
version is the mirror image — the value is already in the caller's frame at
`4+4*i(%esp)` (before the frame is built), and the ParamRef emits nothing while
every reader folds that slot as a memory operand. Both halves already exist
(`binop_loc` -> `BinopLoc::Slot` reads slots as memory operands; `slot_ref`
already folds `%esp`-relative slots, 1832 such folds are live), so the work is
in the stack-layout model, not in the emitter.

The multiply+add LEA fusion (`imull %esi,%edi; addl %edx,%edi` ->
`leal (%rdi,%rdx),%edi`) was implemented, verified correct by exhaustive
execution over 64,000 input triples, and then REMOVED: an asm census over the
same corpus found ZERO adjacent `imull S,%T; addl D,%T` pairs, so the pass
cost more to maintain than it could ever save. Recording it here so the next
attempt starts from the measurement.

## i686: select lowered to `cmov` (landed)

`dest = cond ? a : b` was always a branch: condition load, `testl`, conditional
jump, one arm stored, unconditional jump, the other arm stored. On the
regression corpus those 984 branchy selects produced the single most frequent
redundant instruction pair in the whole i686 output — `movl N(%esp), %eax`
immediately followed by `movl %eax, M(%esp)`, 15,380 occurrences — because both
arms funnelled through `%eax` into the same place.

`try_emit_select_cmov` folds the shape to

```text
    movl <false>, %d
    testl <cond>, <cond>
    cmovne <true>, %d
```

on the invariant that `cmov` reads flags, so nothing may sit between the flag
producer and the `cmov`, and no operand may move under it. The false-arm store
is deliberately BEFORE the test (`movl` writes no flags) and nothing at all is
between the test and the `cmov`.

Every refusal in the fold is a proof obligation, and two of them were found by
corpus failures rather than by reading the code:

* an **alloca** arm is the slot's ADDRESS (`leal slot`), not its contents, so
  it can never be a `cmov` source. Accepting one emitted `movl 24(%esp),%edi`
  where `leal 24(%esp),%edi` was required, and `join_store_forward_cross_i686`
  failed;
* ordering the test BEFORE the arm store is wrong whenever the destination is
  `%eax`: it overwrites the value the `testl` just read, and an arm whose
  memory operand is based on `%eax` then reads the wrong address. That version
  segfaulted `vector_small_packed_wrappers_m32`;
* a **constant** arm has no `cmov` encoding (the assembler rejects
  `cmovne $0, %eax`), and buying it a scratch register measured WORSE than
  keeping the branch: -347 instructions without constant arms, -194 with one.
  The scratch register costs more than the branch it removes.

Conditions are tested in place: `testl %r,%r` for a register and
`cmpl $0,slot` for a frame slot, neither of which occupies `%eax`.

Measured on the 260-source corpus at -m32 -O2: 260,000 -> 259,860
instructions, 9 files improved, none regressed.

### Dead ends measured on the way, so they are not retried

* **Relaxing the `%ecx` hazard for a register-homed rhs** (`direct_reg_src_ref`
  reads it directly, so the point is genuinely `%ecx`-clean) is not expressible
  as a hazard change: the iterated (Phase 2h) loop evaluates the refinement
  after the operand already has a home, so the premise is circular, and the
  first pass has no assignments at all. Forcing it in measured +558
  instructions corpus-wide: releasing `%ecx` lets MORE parameters get homes,
  which adds frame pressure where it was meant to remove it.
* **Excluding cold single-use values from Phase 2c** removes the push/pop but
  gives the value a fresh dedicated slot instead of the incoming argument slot
  it already occupies (`p1` became `subl $12,%esp` plus three copies).
* **Folding `movl %eax,S ; movl S,%eax`** (218 occurrences) is blocked by
  `# LCCC_VOLATILE_BEGIN/END`, which deliberately classifies the enclosed
  lines as `InlineAsm` so asm-sensitive values stay opaque. That is a correct
  conservative choice and the markers are what is in the way, not the fold.

### affine_consolidate: linear chains folded to one form (landed)

`(x + 5u) + (x + 3u)` is `2x + 8`; `(x + 5u) - (x + 3u)` is the constant 2.
Nothing recognised that, because the chain is spread over several SSA values and
every reassociation pass before this one either refused the shape (it is not a
reduction, so `reassoc_accum` ignores it) or only looked at one operator. On
i686 all three shapes cost **eight** instructions including a callee-saved
push/pop pair in a call-free function:

| shape | before | after | GCC 16.2 |
|---|---|---|---|
| `(x+5)+(x+3)` | 8 | 3 | 3, byte-identical |
| `(x+5)-(x+3)` | 8 | 2 | 2, exact match |
| `x*3 + x*5`   | 8 | 3 | 3, exact match (`shll` vs `sall`) |

The pass itself is `src/passes/affine_consolidate.rs`; the last instruction of
each shape is bought by folding the constant addend into a LEA displacement in
the i686 peephole, which is where `leal (%a,%b),%d` + `addl $k,%d` becomes
`leal k(%a,%b),%d`.

**The interesting part is profitability, not algebra.** The first cut rewrote
every chain it recognised and cost 8 files and +68 instructions. Three rules,
each of which was measured by removing it:

* `resolve` must not descend past a value with **more than one use**. Every node
  it absorbs is then single-use and the rewrite makes it dead. Descending past a
  shared node leaves it alive AND adds the rewrite's own work: +29 instructions
  in `bb_slp_v5.c`.
* a rewrite that absorbs **nothing** is refused. `c == 11` arrives as
  `Sub c, 11`; rewriting it to `Add c, -11` is identical arithmetic, absorbed no
  node, and broke the bitmask builder's merge of `c == 11` with its neighbouring
  equalities in `boolean_merge_threads.c`, losing the one `btl` that replaced
  four instructions.
* the admission test is "at least one node absorbed", **not** "instructions
  saved". The constant addend of `2x + 8` looks like an extra instruction, but
  the backend folds it into the LEA displacement, so `(x+5)+(x+3)` is exactly
  two instructions and a stricter account rejects it wrongly.

Corpus, 260 i686 files at -O2: **-229 instructions, 14 files improved, 0
regressed**. The three micro shapes are pinned by
`tests/regression/check_affine_consolidate.py` in both directions (absorbed and
`CCC_DISABLE_PASSES` control).

Open follow-ups on the same shape, not yet done: the pass is i686-measured but
arch-agnostic, and the cross-architecture audit (item (v) of the brief) has not
been run — `verify` on aarch64/riscv/x86-64 should show the same three shapes
whether the backend's own reassociation gets there first.

### Cross-architecture audit of the affine shape (item (v) of the brief)

The brief asked for every supported architecture, not just i686. The audit
found that **the pass itself was already arch-agnostic and working** — all four
backends fold the three shapes — but that three of them then spent one extra
instruction reaching the final value. Every one of those is now fixed, and each
is measured against the vendor compilers (Clang 23.1.7 cross-compiling all four,
since this sandbox has no cross GCC for ARM/RISC-V):

| arch | shape | before | after | Clang 23.1.7 |
|---|---|---|---|---|
| i686 | `(x+5)+(x+3)` | 8 | 3 | 3, byte-identical |
| i686 | `(x+5)-(x+3)` | 8 | 2 | 2, exact |
| i686 | `x*3+x*5` | 8 | 3 | 3, exact |
| x86-64 | `(x+5)+(x+3)` | 3 | **2** | 2, exact `leal 8(%rdi,%rdi)` |
| ARM | `(x+5)+(x+3)` | 4 | **3** | 3 |
| RISC-V | `(x+5)+(x+3)` | 4 | **3** | 3 |

The three fixes are the same defect in three spellings: a table that bailed out
on "a power of two has no strength-reduced form" before noticing that **2 is the
exception**, because `2x` is `x + x` in one instruction.

* **ARM** — `mov x2,#2; madd` → `add w0,w0,w0; add …, #8`. Two call sites emit
  the same first instruction (the plain multiply and the fused multiply-add);
  they now share one helper so the `c = 2` spelling cannot drift between them.
  My first cut fixed only one of the two and left `add … , lsl #0`, which is not
  an encoding.
* **RISC-V** — `li t2,2; mulw` → `addw t0,t0,t0`.
* **x86-64** — `addl %edi,%edi; addl $8,%edi` → `leal 8(%rdi,%rdi),%edi`. This one
  is subtler: instruction selection writes `x*2` as the 2-byte `addl %r,%r`
  rather than the 3-byte LEA on purpose (same count, one byte shorter), so the
  shape falls BETWEEN `lea_add_fuse` (LEA + add) and `addend_lea_fuse`
  (adjustment + add) — neither pass sees a shape it recognises. It belongs in
  the latter, which already owns "a constant adjustment and an add become one
  LEA"; the new matcher requires the same register on both sides, which is what
  distinguishes a doubling from that pass's two-register shapes.

Corpus deltas: x86-64 **-21** over 240 files (5 improved, 0 regressed),
ARM **-11** and RISC-V **-14** over 119 (3 improved each, 0 regressed).
i686 was already covered at **-229** over 260 (14 improved, 0 regressed).
