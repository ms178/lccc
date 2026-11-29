# SIMD implementation deep audit (§9c) — 2026-11-08

Canonical home of backlog §9c.  `backlog.md` keeps the programme index and a
pointer; this document holds the evidence, the defect register and the fix
plans.  Section numbers `9c.0`–`9c.8` and all `SA-xx` IDs are stable so
references from code, tests and other documents keep resolving.

Audited at `b19f76f`, rebased onto `1df02c0`, then **re-anchored against
`3be2663`** before delivery.  Four upstream commits landed between `1df02c0`
and `3be2663` (AVX-512VL mask-compare API, eight-predicate `vpcmp` folds,
runtime `vpcmp` diagnostics, derived inventory update) and touched four
in-scope files: `include/lcccsimd.h` (+66 lines),
`scripts/gen_lcccsimd.py` (+38),
`src/ir/lowering/expr_builtins_lcccsimd.rs` (+167) and
`src/passes/simd_mask_facts.rs` (+186).  Five anchors drifted and were
recomputed: `gen_lcccsimd.py:186-187` → `:219-220`,
`expr_builtins_lcccsimd.rs:140-141` → `:156-157`, `:463-464` → `:487-490`,
`:489-500` → `:522-560`, `:556-574` → `:554-583`.  The other 65 explicit
anchors resolve in files those commits did not touch.  SA-03/04/05/33 were
re-read against the new `simd_feature_requirements` and remain open:
`vmovdqu64_load` still has no `512` suffix and falls through to
`legacy_simd_feature`, and the `bw` stem list still omits `vpshuflw`/
`vpshufhw`.

A second, implementation-level pass over the SIMD stack — one level deeper than
§9b's assessment: this section audits the *code* of the vectorizer passes, the
SLP packer, the x86 SIMD lowering, the VEX/EVEX encoder and the IR/intrinsics
plumbing line-by-line, not just their measurable behavior. §9b remains the
programme; this section adds the defect register that programme must burn down.
§9a (SSE/AVX *API* audit) is unchanged and not repeated.

Scope read (whole or targeted-deep): `src/passes/vectorize.rs` (39,053
lines, ~28% line-read, 100% grep), `slp_vectorizer.rs` (+joint.rs), the full `vec_*`
satellite family, `simd_mask_facts.rs` core, `src/backend/x86/codegen/
{intrinsics_simd,intrinsics,isel,emit,machinst*,peephole/*}`, the encoder
(`avx.rs` in full, dispatch core of `mod.rs`, `registers.rs`, `xop.rs`),
`ir/intrinsics.rs` classification layer, `expr_builtins_lcccsimd.rs`,
`gen_lcccsimd.py`, `tests/simd/*`, and the SIMD-relevant scripts.

## 9c.0 Evidence legend for this section

- **S** read from source at `b19f76f`/`1df02c0` (audited files identical); every claim carries a file:line anchor
  that was re-verified by a second reader before filing. Runtime consequence
  not yet demonstrated (no built compiler in the audit sandbox; the
  reproducers below are the validation plan — run them first).
- **R** reproduced (none yet in this section; promote on first successful
  reproducer run — the SA-01/02/06/07 kernels are runnable differentials on
  any AVX2+FMA host, the SA-03/04/05 class on any AVX-512 host).
- The i7-14700KF has not been touched by anything here.

Reproducer pack: `tests/simd/audit_repro_2026-11-08.c`,
`tests/simd/check_audit_2026-11-08.py`, `tests/simd/probe_utils.py`,
`tests/simd/simd_shape_matrix.c`, `tests/simd/check_simd_shape_matrix.py`
and `tests/simd/test_audit_pack.py` (committed with this audit; see 9c.6).
Every Gate name below resolves to a row printed by `--list-rows`; a static
test in `test_audit_pack.py` enforces that invariant.

## 9c.1 Findings register

| ID | Class | Sev | Area | One-line summary | Effort |
|----|-------|-----|------|------------------|--------|
| SA-01 | wrong code | **P0** | vectorize.rs | Multi-accumulator dot product emits FMA3 without the `-mfma` ISA gate → SIGILL on AVX2-without-FMA targets | S |
| SA-02 | wrong code | **P0** | slp_vectorizer.rs | Packed-FMA contraction computes `acc − a·b` for `a·b − acc` lanes (sign flip) | S |
| SA-03 | wrong ISA gate | **P0** | lcccsimd permissions | `_mm512_loadu/storeu_si512` permission-classified as AVX, emitter unconditionally EVEX → SIGILL on the Raptor-Lake target itself | S |
| SA-04 | wrong ISA gate | **P0** | lcccsimd permissions | `vpshuflw512`/`vpshufhw512` miss the AVX-512BW requirement (the compare twins were fixed, the shuffles were not) | S |
| SA-05 | wrong code | **P0** | intrinsics_simd.rs | `_mm512_maddubs_epi16` memory-fold arm marked commutative → unsigned/signed operand roles swapped when args[0] folds | S |
| SA-06 | wrong code | **P0** (S, needs runtime confirm) | vec_arx.rs | Exit materialization stores preheader-time state on bypass edges; a state write between preheader and exit is silently reverted | S–M |
| SA-07 | dangling SSA | **P1** (ICE) | arx_vectorize.rs | Word-phi deletion rescans instructions but never terminators → `return j12;` after a round loop leaves a dangling use | S |
| SA-08 | release fallback | P1 | vectorize.rs | Three `debug_assert!(false)` fallbacks fabricate compare predicates / bounds and still count the rewrite as success | S |
| SA-09 | FP contract | P1 | slp_vectorizer.rs | SLP FMA contraction treats `-ffp-contract=on` as `fast` (no statement-tag check) | S |
| SA-10 | dual semantics | P1 | intrinsics/IR | `VecBlendv*` is per-lane-sign-select on AVX2 but per-BIT select in the SSE2 fallback — divergent results for non-canonical masks | S |
| ^ | **CLOSED** | — | — | see §9c.10: sign-lane canonicalisation at every ISA level, gate + `--expect-defect` red path | — |
| SA-11 | wrong code (raw builtin) | P2 | intrinsics_simd.rs | Raw `vfmadd213/231` spellings share the 132 operand placement → three spellings compute three different expressions | S |
| ^ | **CLOSED** | — | — | see §9c.10: all six spellings at 128/256/512 bits on both x86 backends, plus the i686 128-bit arm that was missing entirely (a compiler panic) | — |
| SA-12 | metadata gap | P1 | ir/intrinsics.rs | Masked load family absent from `may_read_memory()`/`reads_pointer_arg()`; consumers protected only by a three-way coincidence | S |
| SA-13 | encoder false-accept | P1 | encoder/avx.rs | VEX.256-only insert/extract/perm2 rows encode all-xmm forms: `vinserti128` xmm→#UD bytes, `vextracti128` xmm→reads ymm silently | S |
| SA-14 | encoder false-accept | P2 | encoder/avx.rs | No imm8 range check on the VEX 0F3A/0F shuffle/permute rows (`vpshufd $300` silently truncates) | S |
| SA-15 | volatile gate | P1 | vectorize.rs | `func_has_volatile_loop_access` traces GEP/Cast/Copy only — phi-merged volatile pointers fail open | S |
| SA-16 | latent soundness | P2 | vectorize.rs | `deduplicate_vector_loads` dedups across blocks with an unjustified dominance comment | S |
| SA-17 | ICE class | P2 | intrinsics.rs | Unhandled-intrinsic backstop is a panic; permission-table/dispatch drift turns a missing row into "internal error" instead of a diagnostic | M |
| SA-18 | availability drift | P2 | x86_builtin_availability | `__has_builtin(__builtin_ia32_vzeroupper)` says AVX, the call emits unconditionally under `-mno-avx` | S |
| SA-19 | latent silent-drop | P2 | encoder | `is_kreg` accepts k8/k9 (no reg_num); `evex_mask_info` maps unparseable masks to "no mask" via `unwrap_or(0)` | S |
| SA-20 | debug panic | P3 | arx_vectorize.rs | `debug_assert_eq!(w, 16)` reachable via I64-counter + self-increment-word hybrid | S |
| SA-21 | missed-opt | P1 | vectorize.rs | Inclusive exit comparisons (`<=`, `>=`) rejected by every recognizer; the byte-IV `inclusive` arms are dead code | M |
| SA-22 | missed-opt | P1 | vectorize.rs | No 128-bit FMA contraction (map/stencil) under `-mprefer-vector-width=128` | S |
| SA-23 | missed-opt | P2 | vectorize.rs | I64/U64 pinned to 2-lane XMM in maps and 2-wide in reductions (`vpaddq ymm` unused) | M |
| SA-24 | missed-opt | P1 | vectorize.rs | No predication/masked stores: any internal branch still vetoes (the §9b F3 35× class) | L |
| SA-25 | missed-opt | P1 | slp_vectorizer.rs | No gather fallback for F32x4/F64x4/I16/I8 families — one unbuildable operand side kills the whole seed | M |
| SA-26 | missed-opt | P1 | slp_vectorizer.rs | Strided/interleaved pairs and any permute/de-interleave pack unsupported (cmul/aos_soa class) | M |
| SA-27 | missed-opt | P2 | slp_vectorizer.rs | 3-lane dword runs and 2-lane u16 pairs produce no candidate at all (no prefix re-seed) | S |
| SA-28 | pass scheduling | P2 | mod.rs | `slp_late` sweep gated on the *narrow pass's* change count — already-narrow byte math never gets the late sweep | S |
| SA-29 | missed-opt | P2 | slp_vectorizer.rs | No reduction awareness in BB-SLP (pair accumulations stay scalar outside the U8 joint tail) | M |
| SA-30 | missed-opt | P1 | vec_load_sink.rs | Only dword/qword lane loads sink — byte/word streams keep the spill traffic the pass exists to remove | S |
| SA-31 | missed-opt | P1 | vec_shuffle.rs | Only 128-bit `pshufd` composes; no 256-bit permute algebra (reverse/aos_soa rows) | S–M |
| SA-32 | missed-opt | P2 | vec_interleave.rs | No 128-bit FMA roots and no FP max roots in the interleave accumulator table | S |
| SA-33 | vzeroupper | P1 | intrinsics_simd.rs | Dirty-upper arming is a `format!("{:?}")` substring test; 19 digit-less EVEX ops (insert/extract/broadcast/permutexvar) never arm it | S |
| SA-34 | carrier frames | P1 | IR/codegen | 512-bit ops still round-trip zmm0↔slot per op; masks re-`kmovq`'d from GPRs per op (SIMD-PERF-1, now on the EVEX path too) | L |
| SA-35 | missed-opt | P3 | intrinsics.rs | `_mm_set1_epi8` ignores `vpbroadcastb` under AVX2 (4-instruction SSE2 splat) | S |
| SA-36 | missed-opt | P3 | intrinsics.rs | `pmaddwd` missing from the 128-bit commutative list (foldable args[0] always materialized) | S |
| SA-37 | IR gap | P1 | ir/intrinsics.rs | Vector loads/stores carry no alignment — `vmovdqa` unreachable even for provably 64-byte-aligned objects | M |
| SA-38 | missed-opt | P3 | vectorize.rs | Reduction accumulator zero-init inserted into `blocks[0]`, not the preheader (cold-path cost + live-range stretch) | S |
| SA-39 | encoder coverage | P2 | encoder | Scatters (0/24), mask↔data bridge (0/10), `vmovhpd/vmovlps` VEX (0/4), BF16 arithmetic 11/45, FP16 scalar-control rows, VPCOM/FMA4 absent | M |
| SA-40 | over-conservative | P3 | byte_count_normalize | Function-scope multi-def veto disables every count loop in a function with one unrelated duplicated value | S |
| SA-41 | kill-switch sprawl | P2 | project | 250 unique `CCC_NO_*` names, three resolution disciplines, per-loop/per-call env reads; 3 documented-but-unwired switches | M |
| SA-42 | structure | P2 | vectorize.rs | 39k lines, 17 fns > 500 lines, stale matmul-only header doc; per-transform re-implementation of IV/exit/preflight proofs | M |
| SA-43 | compile time | P2 | vectorize.rs | Recognizer cascade runs every analyzer on every declining loop; `set_reject` is first-write-wins (shallow diagnostics) | M |
| SA-44 | disjoint engines | P2 | mask facts | The round-8 ISPC `simd_mask_facts` engine and the loop vectorizer share zero code; two mask vocabularies | M |
| SA-45 | dispatch debt | P2 | intrinsics.rs | `emit_intrinsic_impl` is a 6.6k-line match; commutativity/width/purity classified in 5+ independent tables (SA-05 is the product) | M |
| SA-46 | compile time | P3 | intrinsics*.rs | Per-instruction `env::var_os` probes (`CCC_DEBUG_VDEFER` & co) in hot emitters; undocumented knobs | S |
| SA-47 | IR design | P1 (design) | ir/ | No vector type in the IR type system; ~262 `Vec*` enum variants encode (type×lanes×op×policy) in names; no verifier arm for intrinsic operand contracts | L |
| SA-48 | name grammar | P3 | lcccsimd | Width/class tokens in `__lccc_simd{W}_{cls}_*` parsed and discarded; header ships 330 `512_i_`-prefixed non-512 names | S |
| SA-49 | table sprawl | P2 | 5 layers | One instruction described in up to five tables; permission ratchet asserts non-emptiness, never correctness (SA-03/04 are the proof) | M |
| SA-50 | header contract | P2 | include/ | Bundled SIMD headers have zero feature-macro gating (0 plain `#if` lines; only the include guard); mixed GCC-idiom `#ifdef` code diverges silently | M |
| SA-51 | verifier off | P2 | verify.rs | IR verification of the CFG-mutating satellites is opt-in (`CCC_VERIFY_IR`); SA-07's class is structurally catchable | S |
| SA-52 | invariant panics | P3 | satellites+SLP | ~35 invariant-guarded `unwrap/expect/unreachable` sites on user-reachable paths; caps (24 rounds/64 packs/depth 16) decline silently | S |
| SA-53 | test infra | P1 | tests/simd | The committed CI gate never compiles with any `-m` flag (no `-mavx2 -mfma` row); no CI-wired intrinsic coverage; `check_avx_sse_transitions.py` unwired and its documented `--cfg` mode doesn't exist; saxpy/sqrt timing defects frozen | M |
| SA-54 | minor bundle | P3 | various | Dead `LCCC_FORCE_*` docs, obfuscated boolean at the reduction dispatch, `Movss128` duplicated AVX2 branch, `kmovq` for 16-bit masks, rotate-count `1..31` vs `1..=31` twins, pshufb-gate comment says SSSE3/checks SSE4.1, dead broadcast-table rows, cpu_model gather provenance with no field, i686+AVX2 byte-count width question | S |

## 9c.2 P0 items in full

#### SA-01 · P0 · S — multi-accumulator dot product bypasses the FMA ISA gate
**Why.** `-mavx2 -mno-fma` is a legal configuration (AVX2 does not imply FMA3;
the driver feeds `set_x86_fma_enabled` from a separate `x86_isa.fma` flag).
A loop with *two* independent dot-product accumulators (`s1 += a[i]*b[i];
s2 += c[i]*d[i];`) reaches the multi-reduction arm of
`transform_reduction_avx2`, which selects the fused form from
`fp_contract == FpContract::Fast` **alone** — the single-accumulator arm 600
lines above correctly requires `fp_contract == Fast && x86_fma_enabled()`.
The backend lowers `VecFmaF64x4/F32x8` to `vfmadd231pd/ps` with no ISA check
(the pass-side gate is the only protection, per the file's own comment at
vectorize.rs:179-181). Result: EVEX-clean AVX2-without-FMA silicon executes
`vfmadd` → SIGILL. Same defect class as the matmul-arm fix documented at
vectorize.rs:813-818; the sibling arm was missed.
**Where.** `src/passes/vectorize.rs:30646,30654` (`use_fma = fp_contract ==
FpContract::Fast` in the `(ReductionKind::DotProduct, F64|F32)` multi-reduction
tuples) vs `:30511-30514` (correct single-arm gate); emission
`rewrite_reduction_body` `:6505-6510`; backend `src/backend/x86/codegen/
intrinsics.rs:7547-7550` (`VecFmaF64x4 => vfmadd231pd`, unconditional).
Reachability: `analyze_secondary_accumulator` (`:5947`, kind match at
`:6091-6115`) admits DotProduct secondaries.
**Plan.** (1) Add `&& x86_fma_enabled()` to both tuples at 30646/30654.
(2) Hoist the predicate into `fma_transform_allowed` (vectorize.rs:442) so the
single arm, the multi arm and the matmul arm share one gate. (3) Add a
backend defense: any `VecFma*`/`VecMadd*` lowering checks the FMA permission
and diagnoses instead of emitting (defense-in-depth for future producers).
**Gates.** Audit pack row `sa01_asm`: compile the two-accumulator kernel with
`-O2 -mavx2 -mno-fma -ffast-math -S` → asm must contain zero `vfmadd`
(today: present). Negative control: the single-accumulator kernel is already
clean. Runtime: run the same binary on FMA-less AVX2 silicon (or
`qemu-x86_64 -cpu SandyBridge,+avx2`) → must not SIGILL.
**Accept.** Audit pack green; `check_fma_gating.sh` extended with the
multi-accumulator case. **Risks.** None identified — the fix only *tightens*
a gate. **Effort** S · **ROI 5**.

#### SA-02 · P0 · S — SLP packed-FMA contraction flips the sign of `a·b − acc` lanes
**Why.** `PackKind::Fma { negate }` computes `acc − a·b` (VecFnma /
VecMadd*Signed(true,false)) whenever the lane op is `Sub` — but for lanes of
the form `mul − acc` (multiply on the lhs), the correct result is `a·b − acc`
(vfmsub). The decomposition records `orientation` (mul-on-lhs) and checks it
for uniformity, then never consults it when choosing the opcode. Every
`r[i] = x[i]*k − z[i]`-shaped store pair — the classic
`out = in*scale − bias` kernel — silently computes `z − x·k` instead.
Default `-ffp-contract` here is `fast` (GCC GNU dialect), so default `-O2
-mfma` builds are affected. The scalar gap-fused detector this pass claims to
mirror *does* distinguish the two orientations (generation.rs:7402-7411:
"`mul_is_lhs` selects fmsub (product - acc) vs fnmadd (acc - product)").
**Where.** `src/passes/slp_vectorizer.rs:4493-4507` (orientation computed,
dropped), `:4583-4592` (`negate: op == IrBinOp::Sub` — orientation-blind),
`:6364-6377` (opcode table: negate → Fnma only; no Fms spelling).
**Plan.** (1) Add the Fms form: a third opcode state (or extend `negate` to
an enum {Fma, Fnma, Fms}) mapping to `VecFmsF64x2/F32x4` and
`VecMaddF64x4Signed(false,true)`/`VecMaddF32x8Signed(false,true)` — all four
already exist in the IR and are emitted by `vec_fma_contract.rs:96-116`.
(2) Select Fms when `op == Sub && orientation == Some(true)`.
(3) Regression kernels: `x[i]*k − z[i]` and the mirrored `k*x[i] − z[i]`,
pairs (F64x2, F32x4) and quads (F64x4, F32x8), plus the already-correct
`z − x*k` orientations as controls.
**Gates.** Audit pack rows `sa02`, `sa02_ctl`, `sa02_nofuse`: runtime checksum vs scalar reference at
`-O2 -mfma` (mismatch today); asm-shape: the mul-on-lhs Sub shape must emit
`vfmsub…`, never `vfnmadd…`. Mutation: revert → rows go red.
**Accept.** All `sa02`, `sa02_ctl`, `sa02_nofuse` rows green; `tests/regression/
vector_fma_families_cross.c` extended with the new kernels (the existing
`slp_quad_f` has both mul operands varying so it never triggers the pack —
add the uniform-multiplicand variants). **Risks.** Width-exactness of the new
Fms selection (reuse the width-exact table comment at 6354-6377).
**Effort** S · **ROI 5**.

#### SA-03 · P0 · S — `_mm512_loadu/storeu_si512` gated as AVX, emitted as EVEX
**Why.** The permission classifier keys EVEX detection on a `512` name suffix
plus an explicit stem list. The 512-bit load/store helpers are generated with
the mnemonics `vmovdqu64_load`/`vmovdqu64_store` (no `512` suffix, no listed
stem), so `simd_feature_requirements` classifies them as plain **AVX**
(`legacy_simd_feature`: starts_with('v') → `-mavx`). The emitter is
unconditional EVEX (`vmovdqu64 (%rax), %zmm0`). Under `-mavx` (or any
non-512 build) the intrinsic compiles cleanly and produces an AVX-512
instruction → SIGILL on every AVX2-only CPU — **including the project's own
primary target, the i7-14700KF**. The i686 AVX-512 rejection keys on
`uses_avx512` (false here) so i686 fails to diagnose too and falls into an
`emit_unreachable` path.
**Where.** `scripts/gen_lcccsimd.py:219-220` (LOAD512/STORE512 mnemonics),
`src/ir/lowering/expr_builtins_lcccsimd.rs:522-560` (`is_512`/evex stem
list), `:487-490` (legacy fallback), `src/backend/x86/codegen/
intrinsics_simd.rs:1295-1311` (`emit_evex_load_512` unconditional).
**Plan.** (1) Add `"vmovdqu64_load" | "vmovdqu64_store"` to the EVEX
classification (or rename the mnemonics to carry the 512 suffix and
regenerate the header). (2) Extend the permission ratchet
`avx512_permissions_are_subset_and_encoding_specific` with both rows
expecting `[Avx512F]`. (3) Audit the *whole* `lccc_simd_lookup` key set
mechanically against `simd_feature_requirements` for too-weak sets — the
existing ratchet only asserts non-emptiness, which is why this survived
(SA-49). (4) Backend defense: any `%zmm`/`{k}` emission asserts the
function's AVX-512 permission.
**Gates.** Audit pack row `sa03_asm` (diagnose-or-no-EVEX): `-O2 -mavx -S` on a
`_mm512_loadu_si512` TU → must diagnose the missing `-mavx512f` (GCC wording)
and the asm must contain no `%zmm`/`vmovdqu64` (today: compiles + emits);
`--target i686 -mavx` must also diagnose.
**Accept.** Rows green; the mechanical permission audit (Plan 3) committed as
a generated test. **Risks.** Renaming mnemonics churns the generated header
— prefer the stem-list fix first. **Effort** S · **ROI 5**.

#### SA-04 · P0 · S — `vpshuflw512`/`vpshufhw512` miss the AVX-512BW requirement
**Why.** The EVEX.512 forms of `VPSHUFLW`/`VPSHUFHW` are AVX-512**BW**
instructions (GCC places `_mm512_shufflelo/hi_epi16` in `avx512bwintrin.h`).
The names end in `512` so they get `Avx512F`; the `bw` stem list (which
correctly carries `vpshufb`, `vpunpcklwd`, the byte/word compares …) does not
contain `vpshuflw`/`vpshufhw`. Under `-mavx512f` without BW the intrinsic
compiles and emits a BW-only instruction → SIGILL on F-without-BW silicon.
This is the exact class §9a SIMD-PERM-1 already caught and fixed for
`vpcmpeqb/w`/`vpcmpgtb/w` — the shuffle twins were missed.
**Where.** `src/ir/lowering/expr_builtins_lcccsimd.rs:156-157` (table
entries), `:554-583` (bw stem list — no `vpshuflw`/`vpshufhw`),
`scripts/gen_lcccsimd.py:98` (generates both wrappers).
**Plan.** (1) Add the two stems to the `bw` array. (2) Add ratchet rows
expecting `[Avx512F, Avx512Bw]`. (3) Mechanical sweep: diff every
`lccc_simd_lookup` mnemonic against GCC 16.2's per-header name sets
(`avx512bwintrin.h`, `avx512dqintrin.h`, `avx512vlintrin.h`, …) and pin the
feature set per header membership — this closes the whole class, not just
these two (SA-49).
**Gates.** Audit pack row `sa04_diag`: `-mavx512f` (no bw) on
`_mm512_shufflelo_epi16(v, 0x4E)` → must diagnose `-mavx512bw` (today:
compiles); `-mavx512bw` → compiles and assembles.
**Accept.** Row green; the per-header mechanical diff committed and green.
**Risks.** None — gate only tightens. **Effort** S · **ROI 5**.

#### SA-05 · P0 · S — `_mm512_maddubs_epi16` memory fold swaps unsigned/signed roles
**Why.** `vpmaddubsw` is **not** commutative: src1 (vvvv) bytes are unsigned,
src2 (r/m) bytes signed. The canonical path is correct (args[0]→zmm0/src1,
args[1]→zmm1/src2), but the 512-bit dispatch passes `commutative=true`, so
the memory-fold arm — which fires whenever args[0] is foldable, i.e. the
extremely common `_mm512_maddubs_epi16(_mm512_loadu_si512(p), w)` — puts
args[1] in vvvv and the *unsigned byte stream* in r/m, computing
u(args[1])×s(args[0]): every product with a high bit set in either byte is
wrong. The 256-bit twin classifies the same instruction correctly and
documents the exact hazard ("a swap would feed the byte stream to the signed
multiplier — a silent miscompile class", intrinsics.rs:6608-6619); the 128-bit
`sse128_mnemonic_commutative` table excludes `pmaddubsw`. Only the 512-bit
arm is wrong.
**Where.** `src/backend/x86/codegen/intrinsics_simd.rs:519-522`
(`Pmaddubsw512 => emit_evex_binary_512(..., "vpmaddubsw", true)`), fold arm
`:120-125`; correct twins `intrinsics.rs:3555-3568`, `:6608-6619`, `:90-105`.
**Plan.** (1) `commutative=false` at line 521. (2) Unit test mirroring
`avx_minmax_never_commute_left_memory_but_keep_right_memory_folding`
(intrinsics_simd.rs:2142) for `Pmaddubsw512` asserting operand order under
both fold sides. (3) Audit every other `true` in the 512 dispatcher against
the 128/256 tables — extract one shared commutativity table (SA-45) so the
three dispatch layers cannot drift again.
**Gates.** Audit pack row `sa05`: runtime differential at
`-mavx512bw` on the AVX-512 host — `maddubs(a,b)` with a's first argument
forced through memory (spill via `volatile` read of a caller-supplied buffer)
vs register-held; compare against the C reference computed with explicit
`unsigned char`/`signed char` lanes. Mismatch today.
**Accept.** Row green on AVX-512 CI; shared table landed (or the audit at
Plan 3 documents why not). **Risks.** None. **Effort** S · **ROI 5**.

#### SA-06 · P0 (S — must be runtime-confirmed before filing as confirmed wrong-code) · vec_arx exit materialization reverts bypass-path writes
**Why.** `install_exit_materialization` unconditionally stores the
*preheader-time* lane values (`v_init`) at the top of the loop exit block.
The guard proves only that `v_init` is *live* on every exit edge (other preds
dominated by the preheader) — not that the state array still *holds* those
values there. A block dominated by the preheader that writes the state array
and branches to the exit (e.g. an error path between the preheader and the
loop: `if (err) goto out;` after `s[3] ^= K;`) has its write silently reverted
by the materialized stores. The escape check inspects *uses of consumed
scalar values* only; no analysis inspects stores to the state array outside
the loop. vec_arx also does not require the preheader edge to be
unconditional (unlike vec_interleave.rs:430-432).
**Where.** `src/passes/vec_arx.rs:1101-1117` (dominance-only guard),
`:1415-1459` (`val_for` maps every non-loop pred to `v_init`), `:1460-1474`
(unconditional exit stores), escape check `:1004-1045` (consumed-value uses
only).
**Plan.** (1) First: build and run the audit-pack reproducer
(16-word ARX round loop, an `s[3] ^= K` write on a preheader-dominated error
path branching to the exit) at `-O2` vs `-O1`
(`CCC_DISABLE_PASSES=vec_arx`); checksum mismatch confirms the finding (R).
(2) Fix: for every exit target, reject if any block outside the loop but
dominated by the preheader (or any block on a path from the preheader to the
exit that does not pass through the loop) contains a Store/write-intrinsic
targeting the slot domain (reuse `alias::vec_intrinsic_access` + the
`ptr_slot` map), or require every exit-block predecessor to be a loop block
(as `arx_vectorize.rs:1229-1237` already does). (3) Consider requiring an
unconditional preheader edge, matching vec_interleave.
**Gates.** Audit pack rows `sa06` (+ the kill-switch control build);
mutation: revert → red. Page-guard harness per SV-02 for over/under-writes.
**Accept.** Reproducer and control permanent; a ChaCha20-shaped differential
with error paths green. **Risks.** The over-strict fix (exit preds must be
loop blocks) may decline real error-exit loops — measure the corpus before
choosing. **Effort** S–M · **ROI 4**.

#### SA-07 · P1 (ICE class) · S — arx_vectorize deletes word phis whose terminator uses are never scanned
**Why.** The outside-loop pre-scan and the operand rewrite both iterate
`blk.instructions` only; `blk.terminator` is never visited. A word phi that
flows into `return j12;` (`Terminator::Return(Some(word_phi))`), a `Switch`
value, or a `CondBranch` condition is neither rewritten to its
`x_extract` materialization nor rejected — and the phi is then deleted
outright, leaving a dangling SSA use. In default builds (verifier off,
SA-51) the dangling value reaches the backend, whose historical failure mode
is the "value … has no register, stack slot …" ICE (arx_vectorize.rs:1565-1567).
The vec_arx twin *does* scan terminators in its escape check
(vec_arx.rs:1029-1043), proving the discipline exists in the family.
**Where.** `src/passes/arx_vectorize.rs:1019-1031` (pre-scan, instructions
only), `:1666-1681` (rewrite, instructions only), `:1683-1686` (unconditional
phi deletion).
**Plan.** (1) Extend the pre-scan to terminators: reject unless the
terminator uses no word phi (or add a terminator rewrite through
`x_extract` — `Return`/`Switch`/`CondBranch` all take plain operands).
(2) Regression: 20-iteration 16-word ARX double round in scalar locals with
`return j;` (word 12) compiled at `-O2` — must compile and match the scalar
reference checksum.
**Gates.** Audit pack row `sa07`: compile+run (today: ICE expected);
`CCC_VERIFY_IR=1` build should flag the dangling use (SA-51 wiring).
**Accept.** Row green; a `verify.rs` terminator-operand check considered
(SA-51). **Risks.** None — fail-closed only widens. **Effort** S · **ROI 4**.

## 9c.3 P1 correctness/robustness items (compact form)

#### SA-08 · P1 · S — `debug_assert!(false)` fallbacks fabricate semantics in release builds
Three post-preflight sites invent a comparison predicate (`IrCmpOp::Slt`),
a zero trip bound (`0`), or skip a mandatory exit-comparison rewrite while
still counting `changes += 1` — each with a release fallback that silently
continues a transform whose preflight assumption just failed. The map site's
own LOAD-BEARING comment (vectorize.rs:33552-33558) documents that a lost
bound rewrite over-runs both streams by up to one vector. **Where.**
vectorize.rs:12768-12775 (byte-count exit op), :12783-12790 (divided limit),
:33588-33595 (map exit rewrite). **Plan.** Convert all three to fail-closed
`return 0` *before* counting changes — the map preflight at 32627-32649
already demonstrates the pattern; byte-count should re-find the exit `Cmp`
by `dest == p.exit_cmp_dest` like `rewrite_reduction_exit_comparison`
(:24944-24949). **Gates.** Unit test: call the transform with a mutated
header; release build must decline. **Effort** S.

#### SA-09 · P1 · S — SLP FMA contraction ignores `-ffp-contract=on` statement tags
`ctx.fp_contract != Off` admits `OnExpr`, but `OnExpr` licenses contraction
only within one source statement (`fp_contract.rs:54-63`, which the scalar
gap detector and `vec_fma_contract.rs:34-36` both honor via
`fuse_pair(mul_tag, add_tag)`). The SLP pack builder never looks at the tags,
so `t = x[i]*k; r[i] = t − z[i];` contracts under `-ffp-contract=on` —
different numerics than scalar lccc and GCC on the same flags. **Where.**
slp_vectorizer.rs:4466-4470; contradicted by its own docs at :1596-1597 and
:1719-1722. **Plan.** Thread `fp_expr_tags` into `BlockCtx` and require
`fuse_pair` for the lane-def pair (fail-closed on untagged); regression:
cross-statement shape at `-ffp-contract=on` must emit zero `vfma*`, the
single-expression form must still fuse (mirror `check_fma_gating.sh`
contracts 2/3). **Effort** S.

#### SA-10 · P1 · S — `VecBlendv*` has two different semantics depending on the lowering path
The documented IR contract is a per-lane **sign-bit** select
(ir/intrinsics.rs:624-628); the AVX2 lowering (`vblendvps`) implements it;
the SSE2 fallback (`pand/pandn/por`, intrinsics.rs:11649-11654) implements a
per-**bit** select. For canonical (compare-produced) masks they agree; for a
partial-bit mask like a `0x80000000` splat the same IR computes different
results on `-mno-avx` vs `-mavx` targets. No current producer emits
non-canonical masks (vec_relations folds require `canonical_mask`;
simd_mask_facts folds proven images) — latent, but the invariant is enforced
nowhere. **Plan.** Canonicalize the mask in the SSE2 path (`psrad $31`
expansion) so both lowerings implement the documented contract, or pin the
canonical-masks-only invariant with an emitter-time debug assert + doc.
Cross-target differential with a constant partial-bit mask. **Effort** S.

#### SA-12 · P1 · S — masked loads missing from the memory-effect metadata
`may_read_memory()` (ir/intrinsics.rs:2586-2631) lists `Loadu512/256Raw/…`
but not `MaskzLoaduEpi8_{128,256,512}`, `MaskLoaduEpi8_*`,
`MaskzLoaduEpi32/64_512` — all of which emit `vmovdqu8 (%rax), %reg{k1}{z}`
(intrinsics_simd.rs:1320-1365). `reads_pointer_arg()` derives false for them;
the whole 512 family is also absent from `vector_home_width()` (deliberate,
pinned at intrinsics.rs:3769-3772 — but see SA-33/SA-34). Every audited
consumer (dse.rs:575, licm.rs:114, ip_purity.rs:820-826, slp store-interval
legality at slp_vectorizer.rs:2056, iv_strength_reduce address-use
allowlist) happens to fail closed through *other* predicates — a three-way
coincidence, not a designed guarantee. **Plan.** Add the eight masked-load
variants to `may_read_memory()`; extend the metadata test at
intrinsics.rs:3697-3734 (it currently would fail, proving the omission);
audit every `vector_home_width().is_some()` consumer for 512-bit blindness.
**Effort** S.

#### SA-13 · P1 · S — VEX.256-only families encode all-xmm operand forms
`vinserti128/vinsertf128/vperm2i128` route through
`encode_avx_3op_3a_imm8`, whose L-bit comes from `vex_l_from_ops` (0 when
all operands are xmm) — so the xmm spelling emits VEX.128.0F3A /38, an
**undefined instruction** (no such form exists). `vextracti128/vextractf128`
route through `encode_avx_extract_imm8` which hardcodes L=1 — the xmm
spelling encodes the 256-bit row with xmm register numbers, which **decodes
as reading the upper half of %ymm<N>** — silently wrong data. GAS 2.47
rejects both spellings; `validate_operands` skips them ("vinsert"/"vextract"
are mixed-width-exempt, registers.rs:689-690). **Where.** encoder/avx.rs:4495
+ :5856-5858; dispatch mod.rs:5249-5252, :5358-5359. **Plan.** Width-gate
the six mnemonics (insert/perm2: destination and last vector operand must be
ymm; extract: source must be ymm) with GAS's `operand size mismatch`
wording; positive+negative tests per mnemonic × {xmm, ymm, mem}. **Gates.**
Audit pack row `sa13_asm`: assembling `vinserti128 $1, %xmm1, %xmm2, %xmm3`
must fail (today: encodes `c4 e3 71 38 …`-shaped #UD bytes). **Effort** S.

#### SA-15 · P1 · S — volatile loop-access veto fails open through phi-merged pointers
`func_has_volatile_loop_access` (vectorize.rs:35939-36033) traces pointers to
volatile allocas through GEP/Cast/Copy only. A pointer merged by a Phi
(`int *p = c ? &vol : &w;`) is not in the parent map → the function is not
vetoed → the loop over `*p` is vectorized, widening a volatile access (the
exact C11 6.7.3p7 miscompile class the veto exists to prevent). Secondary:
the veto is function-wide, so one volatile access in a cold region disables
every loop in the function (over-veto, missed optimization). **Plan.**
Treat phis whose incoming operands trace to volatile roots as volatile
(iterate to a fixpoint); scope the check to candidate loop bodies rather
than whole functions. Regression: the `c ? &v : &w` loop at `-O2` must not
vectorize; checksum vs `-O0`. **Effort** S.

#### SA-33 · P1 · S — vzeroupper arming misses 19 digit-less EVEX ops
Dirty-upper arming in the generic-SIMD path is `format!("{:?}").contains
("256"|"512")` (intrinsics_simd.rs:317-324). `InsertI32x4/I64x2/I32x8/I64x4`,
`ExtractI32x8/I64x4`, `PermutexvarEp32/Ep64`, `BroadcastI32x4/I64x2/I32x8/
I64x4`, `MaskzInsert/Extract*` write full YMM/ZMM but carry no width digits
→ never set `dirty_upper_ymm` → no `vzeroupper` before `ret`/calls for
functions whose only vector ops are these (all reachable from public
`_mm512_*` macros). This is the F6/SV-08 class one year after the campaign:
the 256-bit paths arm defensively, the EVEX path relies on name substrings.
Also per-op `format!("{:?}")` String allocation. **Plan.** Set the flag
inside `evex_store_dest`/`evex_load_arg_to` (or give the 512 family a
`vector_home_width()==Some(64)` class — also fixes SA-12/SA-34's root);
asm-shape gate: every function whose text mentions `%zmm`/`%ymm` ends with
`vzeroupper` unless it returns a wide vector. **Gates.** Audit pack row
`sa33_asm`: `_mm512_inserti32x4`-only function with a call → both call sites
preceded by `vzeroupper` (today: neither). **Effort** S.

#### SA-53 · P1 · S — the committed CI gate never compiles with SIMD flags or intrinsics
(a) `check_scoreboard.py` runs candidate rows at `-O1/-O2/-O3` only — no
`-mavx2 -mfma`, no `-march=native`, no `-mprefer-vector-width` row anywhere;
the reference is a single `-O0` build. Every 256-bit/FMA auto-vec path —
the entire configuration matrix SV-02 specified — is outside the committed
gate; an FMA-contraction or YMM-tail miscompile passes today. (b) before this audit, `grep` for
`_mm`/`immintrin`/`lcccsimd` in `tests/simd/*.c` returned **zero matches** —
the generated `__lccc_simd*` builtins and every public wrapper (including all
AVX-512 masked loads/stores) had no compile- or execution-presence test.
The reproducer pack now adds three intrinsic TUs and one AVX-512 kernel, but
they are **not** wired into the CI gate, so the *committed gate* still has
zero intrinsic coverage
(SV-05 not started; SA-03/04 are exactly the class a compile-based sweep
would have caught on day one). (c) `check_avx_sse_transitions.py` is
unwired, its documented `--cfg` mode does not exist, its default
`--lccc` path points at `target/release` while CI builds `fastbuild`, and
its legacy-SSE regex misses `pmovzx*/psllw/psrldq/movlhps/haddps/…`.
(d) `saxpy` initializes inside the timed region and `sqrt` reads negative
inputs — the README's "known limitations" are frozen in code rather than
fixed (three one-line kernel edits). **Plan.** (1) Add the three missing
flag rows with the dual-reference scheme (contracting GCC reference when
`-mfma` is on). (2) SV-05 step 1: per-intrinsic compile sweep over the
arity/prototype tables asserting implemented-or-diagnosed under the *minimal*
flags the permission table claims. (3) Wire the transitions script into CI
over `vex_promote_remainder.c` + the scoreboard corpus; implement or delete
`--cfg`; fix the default path. (4) The three kernel edits (checksum-neutral).
**Accept.** A `-mavx2 -mfma`-only miscompile can no longer pass the gate
(mutation-test it); the compile sweep red-rows `vmovdqu64_load` under
`-mavx` until SA-03 lands. **Effort** M · **ROI 4**.

#### Remaining P2/P3 correctness/robustness rows (gate each with one differential or asm-shape assertion when picked up)
- **SA-11 · P2 · S.** Raw FMA3 `213/231` spellings share the 132 operand
  placement (intrinsics_simd.rs:1873-1889, :2112-2128, :1079-1102) — the
  three spellings compute `a·b+c`, `c·a+b`, `c·b+a` from identical args;
  public macros use only 132 so the defect is reachable only through
  user-declared raw builtins. Gate: a `__lccc_simd128_ps_fmadd213ps128`
  prototype call must equal `fma(a,b,c)` under `-mfma` (differential vs
  `fma()`), for all six spellings and the fmsub family before mapping them.
- **SA-14 · P2 · S.** VEX 0F3A/0F imm8 rows never range-check immediates
  (avx.rs:3345, :4218, :5370, :5911, :3359 — contrast vmpsadbw at :4490 and
  the legacy `check_legacy_simd_imm8` at registers.rs:965-1018): `vpshufd
  $300` silently truncates to a different instruction. Gate: `$256`/`$-129`
  matrix per mnemonic must be rejected with GAS wording; byte-equality for
  in-range values.
- **SA-16 · P2 · S.** `deduplicate_vector_loads` (vectorize.rs:6285-6388)
  keys a function-wide `seen` map while its comment claims per-block
  dominance — a future emitter putting equal loads in two loop blocks could
  rewrite uses to a non-dominating def. Gate: IR unit test with equal
  `VecLoad`s in header and body under `CCC_VERIFY_IR=1`.
- **SA-17 · P2 · S.** The unhandled-intrinsic backstop (intrinsics.rs:9036-
  9046) is a panic; permission-table/dispatch drift (the historical
  `vpcmpeqb512` class) turns a missing row into "internal error" on user
  code. Gate: `_mm512_cmpeq_epi8` at `-mavx512f` must produce a
  feature-mismatch diagnostic, never an ICE; generator test asserting every
  allowed raw builtin has a dispatch arm.
- **SA-18 · P2 · S.** `__has_builtin(__builtin_ia32_vzeroupper)` answers
  AVX-gated (x86_builtin_availability.rs:134) while the call emits
  unconditionally under `-mno-avx` (expr_builtins.rs:3628-3636, :3917-3922).
  Gate: the call under `-mno-avx` must diagnose like GCC.
- **SA-19 · P2 · S.** `is_kreg` accepts `k8`/`k9` with no `reg_num`
  (registers.rs:231-235) and `evex_mask_info` maps unparseable masks to "no
  mask" via `unwrap_or(0)` (avx.rs:822-834). Gate: `vcmpps … %k8` and a
  forged `{%k12}` fail with oracle wording, never encode.
- **SA-20 · P3 · S.** `debug_assert_eq!(w, 16)` (arx_vectorize.rs:995) is
  reachable as a debug-build panic via the I64-counter + self-increment-word
  hybrid (census admits `candidates==16 && other_phis==1` at :653, counter
  re-classified at :942-956). Gate: the hybrid fixture as a unit test must
  decline, not panic.

## 9c.4 Performance/missed-optimization items (compact form)

- **SA-21 · P1 · inclusive exits rejected everywhere.** `strict_cmp_matches_integer_type`
  (vectorize.rs:20191-20199) admits only `Slt/Ult`, so `i <= n` loops never
  identify an IV ("[VEC-MAP] BAIL: no IV phi"). The byte-IV fusion's
  `inclusive` arms (33764-33795, with a LOAD-BEARING comment) are **dead
  code** today — and the quotient logic would be wrong if the matcher were
  relaxed without touching it (floor-division + `<=` over-covers). Plan:
  admit `Sle/Ule` end-to-end with ceiling quotients + `+1` trip accounting
  and un-dead the inclusive arms, or delete the dead arms and
  `debug_assert!` the invariant. Gate: `i <= n` map loop at `-O2 -mavx2`
  must vectorize with correct trip semantics. Effort M.
- **SA-22 · P1 · no 128-bit FMA contraction.** Map/stencil `madd_op` requires
  `avx2` (vectorize.rs:33090-33097, :18972), so `-mprefer-vector-width=128
  -mfma -ffp-contract=fast` emits separate `vmulpd`+`vaddpd` xmm pairs —
  one extra µop per FMA site on exactly the width-capped configuration.
  Plan: `VecMaddF64x2/F32x4` selection when `!avx2 && x86_fma_enabled()`
  (the matmul FmaF64x2 path proves the 128-bit emitter exists). Effort S.
- **SA-24 · P1 · no predication (the §9b F3 35× class, restated with
  line precision).** Every family vetoes internal CondBranch
  (vectorize.rs:9674-9684 et al.); the 16-round `if_convert` fixpoint
  mitigates diamonds only. No masked-memory or per-lane condition model
  exists (the only "masking" is lane-value blends for one guarded-I32
  shape). Plan per SV-03/SV-06 S2; the `MapExpr::Select` machinery +
  `proves_private_stack_object` (:8406) are the existing seeds. Effort L.
- **SA-25 · P1 · SLP gather fallback missing for most families.** `pack2`
  exists only for (I32|U32,2)/F64x2/I64x2, `pack4` only for I32x4
  (slp_vectorizer.rs:489-496, :5051-5084); one unbuildable operand side
  kills the whole seed — no partial vectorization, no insert/extract-chain
  fallback (GCC's `vec_insert` lowering). Direct BB-level contributor to the
  `select_f32`-class gaps. Plan: `VecPackF32x4/F64x4`-style gathers or
  `VecInsertLane*` chains as the *fallback* tier of the cost model. Effort M.
- **SA-26 · P1 · no strided/interleaved packs in SLP.** Seeds and MemLoad
  packs require byte deltas of exactly the lane size (:3836-3842, :2199);
  AoS real/imag pairs (stride 2×lane), 2-of-3 structs, reversed lanes never
  group; `PackKind` has no permute member at all (no shuffle-reuse
  modeling). Matches §9b F3's `cmul` 2.5×/`aos_soa` 2.6× rows. Plan: accept
  `delta == k·fam.size` with a de-interleave (`unpckl/h`) pack kind, costed
  against scalar; AoS-pair differential from `tests/simd/aos_pair_shapes.py`.
  Effort M.
- **SA-30 · P1 · vec_load_sink only knows dword/qword lanes.**
  vec_load_sink.rs:56-79 admits `VecLoad{F64x4,F32x8,I32x8,I64x4,F64x2,
  F32x4,I32x4,I64x2}` — byte/word lane loads (`VecLoadI8x16/I8x32/I16x8/
  I16x16`, `VecLoadWidenI32ToI64x2`) never sink, so byte-lane conditional
  maps keep the two-extra-memory-µop traffic the pass exists to remove.
  Plan: confirm the VLFOLD window accepts byte/word lane loads as memory
  operands, extend the match, re-run the saxpy-shaped test. Effort S.
- **SA-31 · P1 · no 256-bit shuffle algebra.** `vec_shuffle` composes only
  `VecShufdI32x4` (whole pass, 95 lines); AVX2 `vpermq/vperm2i128/vpshufb`
  chains never compose/factor — the `reverse` 6.9× and `aos_soa` 2.6× rows
  are still unaddressed at this layer. Plan: add the 256-bit shapes with the
  same private-producer discipline; compose/identity/factor triples at 256
  bits in `vec_shuffle_tests.rs`. Effort S–M.
- **SA-34 · P1 · 512-bit carrier frames + per-op k-reloads (SIMD-PERF-1 on
  the EVEX path).** Every generic-SIMD 512-bit op loads args from slots into
  zmm0–2 and stores back (intrinsics_simd.rs:20-68); masks are GPR scalars
  re-`kmovq`'d per op (:1314-1317); no ZMM/YMM16-31 register class
  (machinst pool = xmm2–15; `vec_live_regs` is the only mitigation, flushed
  by control flow/calls). Plan: short-term extend the deferred-store
  mechanism to the 512-bit emitters + a `VecKmov` fusion peephole; long-term
  SV-09 (opmask/ZMM allocator class). Ratchet: `_mm512_add_epi8(
  _mm512_add_epi8(x,y),z)` must contain no `vmovdqu64 %zmm0, mem` between
  the two `vpaddb`s. Effort L (short-term S–M).
- **SA-37 · P1 · vector loads/stores cannot express alignment.** All
  `VecLoad*/VecStore*` are unaligned by construction (ir/intrinsics.rs:299-315);
  alignment exists only on allocas. `vmovdqa/vmovaps` is unreachable from
  auto-vec code even for `__attribute__((aligned(64)))` statics. Plan: an
  `align` payload (log2) or `VecLoadAligned*` family fed from lowering's
  object-alignment facts; backend selects `vmovdqa` when `align >= width`.
  Gate: 64-byte-aligned static copy loop must emit aligned moves. Effort M.
- **SA-23/SA-27/SA-28/SA-29/SA-32/SA-35/SA-36/SA-38/SA-40** — smaller
  missed-optimizations, each with a one-line reproducer in the register
  table: I64 2-lane cap (:1271-1275, :1226-1234), 3-lane/`len==2`-u16 SLP
  seed gaps (:2229-2245), `slp_late` gated on narrow's `n > 0`
  (mod.rs:3221-3226), no SLP reduction packs, no 128-bit FMA/FP-max
  interleave roots (vec_interleave.rs:121-236), `SetEpi8` 4-instruction
  splat under AVX2 (intrinsics.rs:2691-2699), `pmaddwd` absent from the
  128-bit commutative list (:90-105), accumulator zero-init in `blocks[0]`
  not the preheader (:30475-30483), function-scope multi-def veto in
  byte_count_normalize (:342-344).

## 9c.5 Structural/technical-debt items (compact form)

- **SA-41 · kill-switch sprawl (F2/SV-12 updated).** 250 unique `CCC_NO_*`
  names project-wide (was "more than sixty" at the §9b census), three
  resolution disciplines (per-TU `var_os` Cells; per-TU `var().is_ok()`;
  per-loop/per-call `var().is_err()`), plus `CCC_DISABLE_PASSES` names —
  `arx_vectorize` carries *two* independent kill switches
  (arx_vectorize.rs:1705-1706 + dispatcher name), `vec_arx` has only the
  dispatcher name (naming asymmetry), bytecmp uses the `LCCC_` prefix.
  vectorize.rs alone re-reads `LCCC_DEBUG_VECTORIZE` 34× per function after
  the driver already resolved it, and `CCC_NO_STENCIL_VEC`/
  `CCC_NO_LOOP_VEC_MAX` are read per candidate loop — against the file's own
  documented discipline (:212-238) and the mod.rs comment "No pass reads the
  process environment any more" (:1811-1819). Value-vs-presence semantics
  also diverge: `CCC_NO_X=0` still disables X on the `var().is_ok()` sites.
  Plan: one `KillSwitch` registry (name → per-TU Cell + setter + doc entry);
  macro/generator so an unregistered switch fails CI; fold the per-loop
  readers in; `--print-kill-switches` diagnostic. Effort M.
- **SA-42 · vectorize.rs structure (SV-12 updated).** 39,053 lines, 526 fns,
  17 fns > 500 lines (`transform_map_vector` 1,513; `transform_reduction_sse2`
  1,506; `transform_reduction_avx2` 1,378; `analyze_reduction_pattern` 1,600;
  …); the header still says "Only handles matmul-style patterns". Each
  family re-implements exit-comparison preflight, IV fixed points, byte-IV
  construction and signed-div-2^k sequences — the duplication is the
  mechanism behind SA-01 (one arm of a pair fixed, the other not) and
  SA-08 (each copy has its own failure mode). Plan: `LoopShape` summary
  struct + shared preflight/div helpers; split by family behind the existing
  `#[path]` submodule pattern (`strict_i32_pack.rs` proves it works).
  Effort M.
- **SA-43 · cascade cost + shallow diagnostics.** A loop nothing matches
  pays for every analyzer (each rebuilding def maps, each re-reading the
  debug env); `set_reject` is first-write-wins so `LCCC_WHY_NOT_VECTORIZE`
  reports the earliest superficial refusal, not the binding constraint —
  degrading the explainability the charter demands (§57). Plan: a cheap
  per-loop `LoopFingerprint` prefilter; last-write-wins (or ranked) reject
  reasons; measure on a large TU. Effort M.
- **SA-44 · two disjoint mask engines.** The round-8 ISPC transplant
  (`simd_mask_facts.rs`, commit 24e5e84) implements exactly the
  masked-tail/masked-store semantics model the loop vectorizer lacks — and
  shares zero code with it (no imports either way; vectorize.rs's own
  lane-mask reasoning at :10900-10915 and :17876 is a second vocabulary).
  Both a duplication risk (two notions of "mask" with different exactness
  contracts) and the biggest single opportunity: wiring `masked_form` into
  map/stencil tails would replace scalar mirror loops with masked epilogues.
  Plan: adopt `MaskFamily` as the shared type; pilot the map remainder;
  long-term move the cascade's legality questions onto it. Effort M (pilot).
- **SA-45/SA-49 · table sprawl (SV-11 updated, now with five layers).** One
  instruction is described in up to five places: the generator table
  (`gen_lcccsimd.py`), the Rust lookup (`lccc_simd_lookup`), the arity table
  (`intrinsic_arity.rs`, 576 rows), the permission fn
  (`simd_feature_requirements`), and the emitter arm — plus the encoder's
  six tables (FND-verified dead rows: `vdpphps`, `vcvt2ps2phx` sit in the
  broadcast table with no dispatch arm). The permission ratchet asserts
  non-emptiness, never correctness — SA-03/SA-04 survived it. Commutativity
  is classified in three independent lists (SA-05's direct cause).
  Plan: one machine-readable instruction table (mnemonic, forms, encoding
  class, ISA set, commutativity, memory effects, cost) from which the
  generator, permission fn, arity table, emitter dispatch and encoder rows
  are generated, with a no-diff regeneration gate. Effort M–L.
- **SA-47 · no vector type in the IR.** ~944 `IntrinsicOp` variants (~262
  `Vec*`) encode (element type × lanes × op × policy) in names; `dest` is
  untyped (`result_type() → None`); the IR verifier has no `Intrinsic` arm
  at all — a pass feeding `VecAddI32x8` an `F64x4` operand produces IR no
  layer can reject. Adding AVX-512 predication or a new policy multiplies
  variants instead of setting a flag. Plan (staged): (1)
  `IntrinsicOp::operand_contract()` table checked by `verify.rs`; (2) an
  `IrType::Vector(elem, lanes)` so `dest`/`args` type-check like every
  other op. Effort M then L.
- **SA-50 · bundled headers have zero feature gating.** Zero plain `#if`
  lines in 1,489 lines of `lcccsimd.h` (the only conditionals are the
  include guard); 228 `static __inline__` wrappers; `xmmintrin.h` pulls it in unconditionally so *every* TU sees
  all 512-bit names. GCC's `#ifdef __AVX512F__` detection idioms silently
  behave differently; the 15 `__target__("avx")` VTEST wrappers are usable
  from non-AVX TUs while every other wrapper is not — an inconsistent
  availability contract inside one header. Plan: pick one model (GCC-style
  macro gating or uniform `__target__` attributes) and generate it from
  the SA-49 table. Effort M.
- **SA-51 · verifier default-off for the CFG-mutating satellites.**
  `verify::mode()` is `Off` unless `CCC_VERIFY_IR` is set; the four
  satellites that mutate CFG/SSA most aggressively (vec_arx, arx_vectorize,
  vec_interleave, vec_load_sink) are verified only opt-in — SA-07's dangling
  use is structurally catchable and would flow to the backend silently
  today. Plan: enable `Mode::Report` after those four in CI; default-on
  structural verify for passes that delete defs. Effort S.
- **SA-52 · invariant panics and silent caps.** ~35 `unwrap/expect/
  unreachable!` sites on user-reachable paths across the satellites and SLP
  (each defended by a construction-time invariant today — ICE-on-refactor
  landmines, e.g. slp_vectorizer.rs:6376 is exactly where a future
  `family_for` extension without an op-table update would crash); SLP's
  24-round/64-pack/depth-16 caps decline silently with no reason codes.
  Plan: `let … else { return None }` re-matches; reason codes under the
  debug flag; a static ratchet on the panic-site count. Effort S.
- **SA-39 · encoder coverage gaps ( assembler-level, distinct from §9b F5's
  *intrinsics* counts).** Present/absent vs the pinned GAS-2.47 oracle:
  scatters 0/24 (validator scaffold already accepts their VSIB shapes —
  they die at dispatch with a non-GAS diagnostic), mask↔data bridge
  (`vpmovm2*/vpmov*2m/vpbroadcastm*`) 0/10 — the only legal way to
  materialize/consume masks in vector code, blocking SV-09 codegen;
  `vmovhpd/vmovhps/vmovlpd/vmovlps` VEX 0/4 (core FP loop data movement);
  BF16 arithmetic 11/45; FP16 scalar-control/convert rows absent (packed
  ph is 106/117); XOP VPCOM + vpmadcs* missing; FMA4 0/20 (should be a
  *diagnosed* gap, not `unhandled instruction`); AVX512F scalar
  `vrcp14ss/sd`+`vrsqrt14ss/sd`+28-prefetch missing; VP2INTERSECT absent.
  Note the *positive* result: AVX-VNNI (all 3 tiers), F16C, GFNI, VAES,
  VPCLMULQDQ are **encoder-complete** — §9b F5's 0/8, 0/4, 3/30 counts are
  intrinsics-header counts; the encoding half of SV-10 is done. Plan per
  family: dispatch rows + GAS byte-equality gates; derive "unsupported"
  diagnostics from the oracle for known mnemonics. Effort M.
- **SA-54 · minor bundle.** Dead documented switches (`LCCC_FORCE_AVX2`
  documented at vectorize.rs:86, zero read sites — doc lint candidate);
  obfuscated `force_two_wide || (!neon && !force_two_wide)` at :1023-1028;
  duplicated `Movss128/Movsd128` AVX2 branch (intrinsics_simd.rs:1822-1837);
  `kmovq` for 16-bit masks (:1314-1317); rotate-range twins `1..31` vs
  `1..=31` (arx_vectorize.rs:777 vs :837 — n=31 idiom silently unrecognized);
  pshufb-gate comment says SSSE3, checks SSE4.1 (vec_arx.rs:588-590);
  duplicated byte-rotate mask machinery across the ARX twins (drift risk);
  `evex_arg_mem` (EVEX-named) reused for VEX folds; cpu_model cites a
  VPGATHER ADL-P measurement no field consumes; `byte_sum_width` gates
  Xmm16 on x86-64-only intrinsics but not Ymm32 (i686 `-m32 -mavx2` question
  to settle); `vzeroupper`-script `--cfg` ghost mode (SA-53c).

## 9c.6 Artifacts committed with this audit

- `tests/simd/audit_repro_2026-11-08.c` — C99 entry-point library, one
  `argv[1]` per row (`list` enumerates all eight).  SA-02 now covers the full
  orientation matrix (F64x2 pair, F64x4 quad, F32x4 quad, F32x8 oct, mirrored
  `k*x − z`, plus three `z − x*k` controls); SA-05 has an in-binary scalar
  reference and an intrinsic-free control; SA-06/07 are ChaCha20-shaped
  differential kernels; SA-01 has two- and one-accumulator numeric contracts.
  Exact power-of-two inputs, float bits via `memcpy`, unsigned wraparound
  only, AVX-512 behind predefined macros with a scalar fallback: warning-free
  under fourteen GCC warning flags and clean under ASan+UBSan.
- `tests/simd/vector_home_call_loop.c` — §9c.10.12's measurement reproducer:
  a one-instruction `noinline` callee in a 200k-iteration call loop, best-of-20
  `rdtsc`, so the number isolates *caller* spill overhead.  Measures, does not
  assert; warning-free under fourteen GCC flags.
- `tests/simd/probe_utils.py` — dependency-free process layer.  Process-group
  kills on timeout, raw `(rc, stdout, stderr)` for every compile, host CPUID
  reading, and a diagnostic classifier that refuses to call an ICE, a timeout
  or a missing toolchain a "diagnostic".  Both drivers share it.
- `tests/simd/check_audit_2026-11-08.py` — 15 rows: 9 open findings,
  6 controls.  Controls make `REGRESSION` reachable.  Asm oracles prove the
  kernel was emitted (function label + a multiply) before asserting anything
  about instructions; `sa33_asm` additionally requires `vzeroupper` *after*
  `vinserti32x4`.  Runtime rows gate on host CPUID; `-ffp-contract=fast` is
  pinned for SA-02 with an `=off` control; `-std=c99` is pinned for both
  candidate and reference.  SA-07's expected ICE is counted only when the
  compiler genuinely crashed (ICE/panic/assertion text or a POSIX signal);
  a feature diagnostic, bad flag, missing toolchain or timeout is a hard
  infrastructure `ERROR`, so a broken toolchain cannot fabricate evidence.
  `--self-test` proves all 31 status/classifier rules, `--list-rows` emits
  the machine-readable contract, `--json` writes
  a schema-1 receipt and creates parent directories, `--strict` inverts open
  rows.  A compiler without the findings (GCC) is strict-green.
- `tests/simd/simd_shape_matrix.c` — 29 bit-exact differential shapes in
  three complexity tiers, distilled from `tests/bench/k_*.c`,
  `tests/benchmark/kernel_corpus/k*.c`, `tests/simd/*.c` and the
  ms178/archpkgbuilds packages (zlib-ng, gzip, zstd, SQLite, expat, curl,
  glibc, Linux jhash, LightPixel, simdjson, Chromium/Skia, FFmpeg,
  libjpeg-turbo).  Each shape has a `fast()` implementation and a
  de-optimized `ref()` oracle with a volatile induction variable; `fold()`
  is a strictly serial FNV-1a chain.  Portable to AArch64/RISC-V/i686: no
  POSIX calls, no `_Static_assert`, no allocation in the compared path.
- `tests/simd/check_simd_shape_matrix.py` — 12 optimization/ISA flag-set
  rows (`-O0`…`-O3`, `-Os`, three `-ffp-contract` modes, `-mavx2 -mno-fma`,
  `-mprefer-vector-width=128`, `-mavx512f -mavx512bw`, `-march=native`),
  each checked against one shared `-O0` reference build.  Optional ASan+UBSan
  leg and a `bench` mode reporting median ns/iteration on the host CPU.
  Every row is a control: there is no "expected failure" escape hatch.
- `tests/simd/test_audit_pack.py` — 16 unittest cases picked up by the
  existing CI `python3 -m unittest discover -s tests/simd -p 'test_*.py'`
  step.  Adding a test file changes no workflow text, so the sharded lane
  plan stays byte-identical and `check_ci_lane_plan.py` stays green.  The
  tests cover traceability, dead entry points, the status lattice,
  crash-vs-diagnostic classification, zero-warning compilation, ASan/UBSan,
  strict-green end-to-end harness behaviour, independent oracles, the shape
  matrix, injected wrong-code mutations, and the freshness of the source
  claims below.  Two mutations are permanent CI tests: flipping one SA-02
  sign and perturbing one shape accumulator must both turn the harness red.

The lccc-dependent driver is intentionally **not** a hard CI gate: 54/54
findings are S-evidence only, so a candidate build that does not exhibit an
open finding would report `STALE-OPEN` (hard in default mode) and could turn
CI red for want of a runtime confirmation.  It becomes a gate once §9c.1's
S→R promotions land; the self-contained harness tests are gated today.

Run order for an implementation agent:

```sh
python3 tests/simd/check_simd_shape_matrix.py --candidate gcc --reference gcc --sanitize --bench
python3 tests/simd/check_audit_2026-11-08.py --lccc "$(which gcc)" --strict   # harness oracle
python3 tests/simd/check_audit_2026-11-08.py --lccc target/fastbuild/lccc --reference gcc-16
python3 -m unittest discover -s tests/simd -p 'test_*.py'
```

## 9c.7 Status updates to §9b (measured against `b19f76f` source)

- **SV-01/F1:** correctness fix confirmed present (backend dead-offset
  suppression repair, per §9b.5); the *performance* half (interleave
  vectorization) remains open — map analysis still requires contiguous
  unit stride (:9975-9990).
- **SV-03:** not started (no scalar if-conversion of select/min/max/clamp
  diamonds; SA-24 restates the loop-level half).
- **SV-06:** not started (no VF selection, no cost model, no legality
  framework — SA-42/SA-43 add the structural detail).
- **SV-07:** still open by design (isa.rs:46-48 caps AVX-512 CPUs at V3
  "since lccc emits no EVEX code" — now inaccurate for *intrinsics* code
  after 24e5e84 wired masked EVEX helpers; the cap policy needs re-reading
  against that fact).
- **SV-08/F6:** substantially fixed (all three emission sites + a
  conservative elision peephole); one hole remains → **SA-33**.
- **SV-09:** assembler coverage is now near-sufficient for F/BW/VL/DQ/
  VNNI/VBMI*/BITALG/VPOPCNTDQ (SA-39 matrix); blockers are scatters, the
  mask bridge, and the codegen-side items SA-34/SA-47.
- **SV-10:** the encoder half is done (VNNI/F16C/GFNI/VAES/VPCLMUL
  complete); the intrinsics half is §9b F5, unchanged.
- **SV-11:** open, reinforced (SA-45/SA-49 with five-layer evidence and
  two dead oracle rows).
- **SV-12:** open, worse (SA-41: 250 names, three disciplines).
- **§9b F7 note "AVX-512 only as types":** now partially stale —
  `x86_avx512vl_available_pub()` is consumed by `vec_arx`/`arx_vectorize`
  (vprold selection) and 24e5e84 wired masked EVEX intrinsics; the
  *auto-vectorizer* still emits zero EVEX.

Post-audit commits (`1df02c0` → `3be2663`, PR #1139), re-scored here:

- **SV-09 / SA-39:** the AVX-512VL mask-compare API is now complete and all
  eight `vpcmp` predicates fold; the 128/256-bit EVEX permission rows in
  `simd_feature_requirements` are a genuine class-level fix (they fail closed
  for `vpcmp*128/256`).  Scatters, the mask↔data bridge and SA-34/SA-47
  remain the blockers.
- **SA-49:** the permission ratchet gained twelve new cases and now asserts
  encoding-specific feature sets for the low-width EVEX family, not just
  non-emptiness.  The *mechanical* whole-table sweep is still open.
- **SA-12:** masked-load metadata must be re-audited against the newly added
  `vmovdqu8_maskz_load256` / all-on masked-store folds before it is closed.
- **SA-44:** `simd_mask_facts` gained a 512-bit constant-broadcast engine;
  it still shares zero code with the loop vectorizer (no imports either way),
  so the duplication finding stands.
- **SA-03 / SA-04 / SA-05 / SA-33:** re-read against the new classifier; all
  four remain open as filed.


## 9c.8 Evidence status and harness contract

| Metric | Value |
|--------|-------|
| Findings in register | 54 (SA-01…SA-54, no gaps, no duplicates) |
| Severity mix | 6 P0 / 19 P1 / 20 P2 / 9 P3 |
| Effort mix | 33 S / 16 M / 3 L / 2 S–M |
| Defect classes | 35 |
| Explicit `file:line` anchors | 70 (5 re-anchored for `3be2663`) |
| Continuation `:NNNN` anchors | 53 |
| Reproduced at runtime (**R**) | 0 / 54 |
| Source-anchored (**S**) | 54 / 54 |
| Findings with an executable row | 9 (16.7 %) |
| Driver rows | 15 (9 open + 6 controls) |
| Shape matrix | 29 shapes × 12 flag sets = 348 differential checks |

**This is a defect register, not a confirmed-bug list.**  The reproducers are
the plan to promote S → R, and §9c.0 says "run them first".  No claim in this
document should be cited as measured wrong-code behaviour until its row has
been executed against a built compiler and the R-grade evidence recorded.

The harness is self-validating: `--self-test` on both drivers (42 rules
total), a mutation-reachable `REGRESSION` path, strict-green behaviour with a
compiler that has none of the findings, independent fast/ref oracles in the
shape corpus, and two permanent mutation tests that inject real wrong-code
bugs into both C corpora and require the harness to go red.  A checker that
cannot fail is decoration; this one cannot stay green under mutation.

## 9c.9 Post-rebase red-team re-audit, measured outcomes (2026-11-08)

Everything below was executed in the recovered workspace against
`origin/main` `782b9f4` with the tag-cache toolchain
(`harness-cache-8`, `d66c5ac881e2`), the fastbuild preset, `-D warnings` and
an active 4 GiB swap file.  Claims from the pre-wipe session are **not**
carried over: every number here was re-measured.

### 9c.9.1 Rebase conflict resolution audit

The harness wipe recreated the branch from a shallow `1df02c0`; the surviving
31 working-tree edits were recovered, unshallowed, rebased onto `782b9f4`
and force-pushed.  Two files conflicted and were resolved to the `main`
side.  A three-way check against the old branch tip `3c25c8c7` proves no
unique patch-side edit was lost:

| File | old bytes | HEAD bytes | diff vs old | patch-only lines removed |
|------|-----------|------------|-------------|--------------------------|
| `scripts/check_maskfacts_vl_matrix.py` | 23,435 | 27,749 | +102 / −1 | 1 (`failures += diag_failures`, generalized in main to `+= diag_failures + sig_failures`) |
| `src/passes/simd_mask_facts_tests.rs` | 237,034 | 242,820 | +179 / −0 | 0 |

`main` is a strict superset: it already contains the set1-signature parity
check and 179 extra mask-facts tests from the earlier merged PR.  The five
auto-merged overlap files (`include/lcccsimd.h`, `scripts/gen_lcccsimd.py`,
`src/frontend/sema/intrinsic_arity.rs`, `src/passes/simd_mask_facts.rs`,
`tests/regression/maskfacts_cross/avx512vl_cmp_matrix.c`) have **zero** diff
against `origin/main`, i.e. their patch-side edits were already merged.

### 9c.9.2 Red-team findings in the NEW logic, and the fixes

Four additional soundness gaps were found by tracing each new code path.
Each is a fail-closed change with a unit test; none relaxes a gate.

1. **ARX exit-extract dominance (SA-07 follow-up).**  The outside-use rewrite
   walked every block outside the loop and replaced a deleted word phi with
   an extract materialized at the top of the exit block.  The pre-scan proved
   only that the use was *rewritable*, not that the extract *dominated* it.
   A sibling-branch, unreachable-block, or exit-block-`Phi` use would become
   invalid SSA (use-before-def in the same block, or a phi reading a value
   from the wrong edge) — a second route to the backend's "cannot be
   materialised" panic.  `transform_arx_loop` now builds a
   `DominanceChecker`, rejects exit-block phi uses, and requires every other
   outside use (instruction **or** terminator) to be dominated by the exit
   block, **before the first mutation**.
2. **Compile-time totality instead of `debug_assert!`.**  The original
   terminator completeness check relied on a debug-only assertion.  Both
   `terminator_uses_any` and `rewrite_terminator_operands` now match the
   `Terminator` enum exhaustively with no wildcard arm: adding an
   operand-bearing variant is a compile error on *every* build, at zero
   runtime cost.  This also removes one `panic_sites` census entry
   (`unreachable!("Fma pack from non-add/sub")` in the SLP packed-FMA form
   was replaced by a total `if/else` chain that degrades to the generic
   path), restoring the ratchet to its 863 baseline.
3. **Computed-goto CFG edges (SA-06 follow-up).**  `terminator_targets()`
   had `_ => Vec::new()`, which hid `IndirectBranch.possible_targets` from
   the exit-predecessor proof.  An indirect bypass into the exit block could
   therefore be clobbered by the inserted `VecStoreI32x4`.  The function is
   now exhaustive and returns the computed-goto targets.  The proof also no
   longer skips `bi == exit_idx`: because `dominates` is reflexive, a
   one-block self-loop exit (whose stores would re-execute) is caught.
4. **`-mcmodel=large` was a silent lie.**  The CLI folded it into the small
   model; the linker then failed above 2 GiB `.bss` with "recompile with
   -mcmodel=large", advice the user had already followed.  It now fails
   early with an actionable diagnostic.  The unbounded YARPGen generator is
   constrained to `--max-array-dims=3` so the fuzz campaign stays inside the
   *supported* code model; an image that still exceeds 2 GiB is classified
   SKIP only when **every** leg fails with the same 32-bit relocation
   overflow (a partial failure stays a hard FAIL).  A true large code model
   — absolute 64-bit symbol addressing plus GOT-safe PIC — is recorded as a
   scoped follow-up, not faked.

The SLP packed-FMA form, the unified FMA ISA gate, the EVEX/BW/DQ permission
rows and the VEX.L=1 width guard were re-read line by line: all operand
orders, arities and `LIG`/immediate-first delegation rules match the GNU as
2.47 authority.  `check_vex_half_width` deliberately returns `Ok(())` for
wrong arity or a symbolic immediate so the encoder — not the guard — owns
those diagnostics.

### 9c.9.3 Measured test outcomes

| Gate | Result |
|------|--------|
| `cargo build --profile fastbuild --locked -j1 -D warnings` | clean (23 s incremental, 13 m 36 s cold) |
| `cargo test --profile fastbuild --lib` | 8477 passed, 0 failed, 10 ignored |
| `cargo fmt --all -- --check` | clean |
| `scripts/audit_census.py --check` | PASS, no metric grew (863 panic sites, 255 undocumented knobs vs baseline 261) |
| `scripts/gen_lcccsimd.py --check` / `gen_x86_builtin_types.py --check` | both clean |
| `python3 -m unittest discover -s tests/simd -p 'test_*.py'` | 41 tests OK (1 skipped: PyYAML optional), 7 driver self-tests wired |
| seven driver `--self-test` totals | 117/117 (39/15/16/5/13/18/11) |
| `check_audit_2026-11-08.py --strict` (built LCCC) | 15/15 PASS, 0 problems |
| `check_assembler_widths.py --require-gas-247` | 16 cases, 8 byte-identical encodings, 0 problems |
| `check_isa_permissions.py` | 97 wrappers, 65 enforced, 32 open, 0 problems |
| GCC 16.2 full ISA matrix + sanitize + bench | 12/12 configurations, 42 shapes, 0 problems |
| Clang 23.1.5 full ISA matrix + sanitize + bench | 12/12 configurations, 42 shapes, 0 problems |
| QEMU cross legs (NEON, SVE, RVV x4 VLEN, i686) | 11/11 configurations, 42 shapes, 0 problems |
| YARPGen 2.0 quick (24 seeds x 4 legs) | 24/24 seeds, 0 problems, 0 SKIP, code-model probe PASS |
| `check_lccc_capability.py` | PASS: 4 pinned option gaps, 3 pinned intrinsics, 0 unclassified diagnostics |

### 9c.9.4 Runtime/hardware evidence (GDB, objdump, Valgrind)

* **GDB 18.1** on `target/fastbuild/lccc -std=c99 -O2 -g`: a breakpoint in
  the ChaCha-shaped bypass kernel is hit twice; `finish` returns
  `0x480bac99` and `0x8d833099`, and the terminator-word kernel returns
  `0xf29489f3`.  GCC 16.2.0 `-O0` prints the same three values.  No ICE,
  no signal, normal exit.
* **objdump** of the same `-O2` binary: the vectorized kernel contains
  8 `paddd`, 7 `pshufd`, 6 `pslld`, 6 `psrld`, 6 `por`, 8 `pxor`.  The
  correctness fixes did **not** take the lazy route of disabling
  vectorization; the packed SSE2 quarter-round schedule survives.
* **Valgrind 3.19** (extracted from the tag-cache Debian package, static
  link to avoid the stripped `ld.so` redirection failure): 14 conditional-
  jump / `set_robust_list` reports, **identical in count and class** for the
  LCCC and GCC 16.2 static binaries, all in glibc `__libc_cleanup_*`,
  `_IO_*` and `__tls_init_tp`; 0 heap bytes in use at exit; **0** diagnostic
  frames reaching the audit kernels in the LCCC build (4 in the GCC build,
  all reached through `printf`).  These are toolchain false positives, not
  codegen memory errors.
* `pahole`, `objtool`, `perf`, `icx`/`icpx`, GDB-based remote oracles: not
  present in the tag cache and the Intel PPA is outside the allowed hosts
  (`SSL_ERROR_SYSCALL`, http=000).  The hosted
  `Authenticated Intel ICX 2026.2 integration` CI lane passes; that is the
  only ICX evidence and it is not claimed as locally executed.  Structure
  layout was checked with `readelf`/`objdump` DWARF instead of `pahole`, and
  stack/CFI metadata with `objdump -dr` instead of `objtool`.  No claim is
  made that the unavailable tools were run.

### 9c.9.5 Honest remaining capability debt (ratcheted, not hidden)

Running the 42-shape strict corpus against `target/fastbuild/lccc` (rather
than a reference compiler) yields 4 tolerated-option warnings
(`-Wconversion`, `-Wshadow`, `-Wcast-qual`, `-Wwrite-strings`) and 3
missing intrinsics (`_mm512_mask_add_epi32`, `_mm512_mullo_epi64`,
`_mm_mask_add_epi32`).  The option warnings are *deliberate*: the GP-22
option-effect ledger treats an accepted-but-inert option as a failure state,
so LCCC warns by name.  Silently accepting them would violate that design
contract, so the debt is pinned in `lccc_capability_gaps.json` and enforced
in both directions by `check_lccc_capability.py`.  A future change that
implements any of the seven capabilities will turn the ratchet red until its
golden is reviewed with a differential test — improvements cannot be
credited without evidence.

### 9c.9.6 CI failure analysis and resolutions

The first post-rebase CI run reported seven red jobs.  Root causes were
identified from check-run annotations (the log blob host is outside the
network allowlist) and fixed at the source:

| Job | Root cause | Fix |
|-----|------------|-----|
| Clippy / Rust 1.99 relocation value contracts | `cargo fmt --all -- --check` diff in 7 hunks of the new encoder/pass code | `cargo fmt --all`; check clean |
| Fast local contracts (shard b) / Assembler and linker contracts | `audit_census.py --check` grew `panic_sites` 863→864 (the SLP `unreachable!`) | total `if/else` form chain; census back to 863 |
| Codegen and runtime contracts (shard a) | `test_15` still expected `OPEN-CONFIRMED` for an injected ICE after SA-07 became a fixed control | test now requires `REGRESSION` + `compiler crash`, and forbids `OPEN-CONFIRMED` |
| Test Suite | aggregate lane requiring every independent lane to pass | resolves with the above |

`tests/regression/check_param_home_contracts.py` invokes the same census
ratchet internally, which is why the single extra panic site reddened two
otherwise unrelated lanes.

Two further red jobs appeared on the first GitHub CI run of the fixed head
and were diagnosed from the full hosted job log (not inferred):

| Job | Root cause | Fix |
|-----|------------|-----|
| Clippy | strict `clippy::bool_assert_comparison` on a new white-box unit test (`assert_eq!(bool, true)`) | `assert!(...)`; `python3 scripts/check_clippy_policy.py` PASS (75 lint names probed) |
| Codegen and runtime contracts (shard a) | `test_07_c_corpora_sanitizers` compiled **and executed** an `-mavx512f -mavx512bw` binary on a hosted runner with no AVX-512; ASan reported `SEGV in _mm512_storeu_si512` at `avx512fintrin.h:9481` | compile both variants on every runner (compile-time coverage preserved), always execute the portable variant, execute the AVX-512 variant only when `/proc/cpuinfo` advertises `avx512f`+`avx512bw`; the restriction is reported, never a silent PASS |

The second is a **test design defect**, not a compiler defect: the corpus's
AVX-512 path is guarded by target predefined macros, so passing `-mavx512*`
legitimately compiles EVEX code that cannot execute on that host.  The
pack's own docstring claimed "green on any runner with a C compiler"; it now
states the gate explicitly.

A naive CPUID-only gate (`avx512f`+`avx512bw` in `/proc/cpuinfo`) was then
tried and **also failed on hosted CI**: the runner advertises both bits, yet
`gcc-16` **16.0.1** + `-fsanitize=address,undefined` produced a faulting
`_mm512_storeu_si512` (identical ASan `SEGV` stack, hosted log
`42504876438/job/128806233757`, step 16).  Advertising an ISA is not proof
that the exact compiler/flag/host combination can execute it.  The final gate
is therefore **executable**: `test_07b` compiles and runs a six-line EVEX
store probe with the identical flags; only a probe that returns 0 authorises
executing the AVX-512 sanitizer leg.  On a failing combination the test
prints an explicit `SKIP <src> AVX-512 ASan runtime: <reason>`, still
compiles the AVX-512 variant under `-Werror`, always executes the portable
sanitizer variant across every shape, and (when the plain EVEX probe works)
executes a **non-sanitized AVX-512 build** as hard correctness evidence.
`test_07b_evex_probe_gate_fails_closed` permanently pins the failure path
with a mocked missing compiler.  No leg is silently downgraded to PASS.

The executable gate itself then exposed a **second** probe defect, again from
the hosted log rather than inference: the first probe was a plain
`_mm512_set1_epi32(7)` + `_mm512_storeu_si512` + `lanes[0] == 7` check,
which GCC **constant-folds away at -O1**.  Its sanitizer build kept the store
(and therefore reported `probe run rc=-4`, i.e. SIGILL), but its plain build
reported `EVEX store executed` on the very same CPU that cannot execute EVEX,
so the "hard evidence" fallback tried to run a non-sanitized AVX-512 corpus
and failed with `rc=-4` (hosted log `42506426020/job/128810582710`, step 16,
three `evidence='plain'` failures).  The probe is now an `asm volatile`
`vmovdqu64 %zmm0, mem` with a memory clobber — an opaque template the
optimizer cannot delete.  `test_07c_evex_probe_is_not_optimized_away`
disassembles the built probe and requires a literal `vmovdqu64 ... %zmm`
instruction; local `objdump` shows `62 f1 fe 48 7f 44 24 ... vmovdqu64
%zmm0,-0x40(%rsp)`.  With both probes now correctly returning `rc=-4` on the
hosted runner, the AVX-512 runtime legs are skipped **with printed reasons**,
the portable sanitizer leg still executes every shape, and the AVX-512
headers are still compiled under `-Werror`.

A fourth hosted CI run (`42507888931/job/128815895842`) showed the
`asm volatile` gate was ALSO too weak: gcc-16 16.0.1 is free to satisfy an
`"x"` constraint with a non-`zmm` register, so the probe executed a VEX
instruction and reported success while the real `_mm512_storeu_si512` in the
corpus still faulted with SIGILL.  The final gate is two-part and **fails
closed**: the probe uses the corpus's own intrinsic with a `volatile` input
plus an opaque memory-clobber barrier (so it cannot be folded), and
`objdump -d` must show a literal `%zmm` operand before the probe is even
executed.  A compiler that narrows the vector closes the gate with the
explicit reason `probe emitted no %zmm store`; a CPU that rejects EVEX
closes it with `probe run rc=-4`.  `test_07c` pins the real-zmm/declined
contract on both probe variants; `test_07d` deterministically mocks a ymm
disassembly and requires the gate to refuse it.  Local `objdump` of both
probes shows `62 f2 7d 48 7c c0 vpbroadcastd %eax,%zmm0` and
`62 f1 fe 48 7f 81 ... vmovdqu64 %zmm0,...`, and both probes exit 0.

Definitive root cause of the four shard-a failures: **the hosted Azure vCPU
advertises `avx512f`/`avx512bw` in `/proc/cpuinfo` but rejects EVEX with
SIGILL** (SIGILL = `rc=-4`; the earlier ASan `DEADLYSIGNAL/SEGV` report was
ASan's signal handler classifying that fault).  Neither the corpus nor LCCC
is at fault; the original test assumed an advertised feature was executable,
and each successive gate was tightened only after reading the full hosted
job log.  No leg is silently downgraded to PASS: skips are printed with
their measured reason, the portable sanitizer leg still executes all 29
shapes, and the AVX-512 headers still compile under `-Werror`.

### 9c.9.7 Three-way host runtime measurement (honest, not a victory claim)

The user requirement is to beat GCC 16.2, Clang 23.1.5 and ICX 2026.2.
That is **not yet achieved** and is not claimed here.  A controlled
same-host measurement (`-std=c99 -O2 -march=native`, 29 shapes, 7 batches x
256 iterations, median ns per shape, identical `all`-mode checksum gate with
29/29 `ok` before timing, 2 vCPU Xeon family 6 model 106) gives:

| Compiler | median ns per shape |
|----------|---------------------|
| GCC 16.2.0 | 127.3 |
| Clang 23.1.5 | 114.4 |
| LCCC (fastbuild) | 184.4 |

Geometric mean of `LCCC / min(GCC,Clang)` across the 29 shapes: **2.79x**
slower.  Worst outliers: `vzeroupper_trans` 11.01x, `fir4` 10.21x,
`bytemask` 9.17x, `utf8_classify` 9.15x, `clamp_u8` 8.42x.  One shape is
genuinely faster (`dot2_multi_acc` 0.61x, i.e. 1.64x faster than the best
reference) because LCCC keeps the two accumulators separate where Clang
fuses them.  Scalar-bound shapes (`adler32`, `fnv1a`, `horspool`,
`memchr_scan`, `base64_decode`) are within 1.0–1.1x, confirming the gap is
in **vector code generation**, not in the harness or the scalar baseline.

This measurement is the quantified baseline for the remaining performance
work; the fixes in this PR are correctness/legality fixes that must not
regress it.  `objdump` confirms the ARX kernel is still vectorized after the
fail-closed proofs (§9c.9.4), so correctness was not bought by disabling
optimization.  Timing is exploratory: 2 vCPU virtual host, no affinity or
frequency control, no order-balanced repeated kernels.

### 9c.9.8 Vendor specification authority

VEX.L=1 half-width operand forms, EVEX/BW/DQ feature requirements and the
GCC 16.2 intrinsic header rows were checked against the repository's
`engineering/isa/` ledger (`intel-sdm-093-compiler-audit.md`,
`intel-sdm-093-section-ledger.json`, `gcc16-sse-avx-reference.json`,
`sse-avx-public-api.json`, `gnu-x86-builtin-types.tsv`) and against the
authority executable GNU as 2.47.20260726 for every byte-level encoding.
The Arm 2026-09 ISA XML from `harness-cache-8` backs the AArch64 NEON/SVE
cross legs; RVV VLEN 128/256/512/1024 coverage is exercised through QEMU
11.1.3 rather than assumed from the specification.  No 2026 vendor PDF was
fetched (Intel's PPA and document hosts are outside the sandbox allowlist);
the byte-exact executable oracles are the stronger authority for the
specific encodings changed here, and the missing full-SDM consultation is
recorded as a limitation rather than asserted.

## 9c.10 SA burn-down round (2026-11-05 session, branch `arena/82457fca-lccc`)

This section records what was **verified in code and changed** in this round.
It also corrects two stale status claims in this document.  Nothing here is
carried over from a previous session's notes: each row was re-read at the
current `main` (`a7f2c9b`) before being acted on.

### 9c.10.1 Status corrections — the header and §9c.7 were stale

The document header and §9c.7 both assert that **SA-03 / SA-04 / SA-05 / SA-33
"remain open as filed"**.  Re-reading the classifier shows the first two were
already fixed by a later commit, each with a named ratchet row:

| ID | Claim in §9c.7 | Verified state at `a7f2c9b` | Evidence |
|----|----------------|------------------------------|----------|
| **SA-03** | open | **already fixed** | `expr_builtins_lcccsimd.rs:553` lists `vmovdqu64_load`/`vmovdqu64_store` in the `evex` predicate, with a comment naming SA-03 and recording the 354-key mechanical sweep; ratchet rows at `:1056-1057` expect `[Avx512F]` |
| **SA-04** | open | **already fixed** | `BW_EXACT` at `:633` carries `vpshuflw512`/`vpshufhw512` (exact names, not stems, because the legacy 128/256 spellings are *not* BW); ratchet rows at `:1059-1060` expect `[Avx512F, Avx512Bw]` |
| **SA-05** | open | **confirmed open, fixed this round** | `intrinsics_simd.rs` passed `commutative = true` for `Pmaddubsw512` |
| **SA-33** | open | **confirmed open, fixed this round** | `emit_simd_op` inferred the obligation from `format!("{:?}").contains("256"/"512")` |

The rows live in `avx512_permissions_are_subset_and_encoding_specific`, so the
two closed findings are gate-protected, not just edited.  §9c.7's sentence is
left in place as the historical record and superseded here rather than rewritten.

### 9c.10.2 SA-05 — fixed, and the whole 512-bit dispatcher audited

`vpmaddubsw` reads **vvvv as UNSIGNED bytes and r/m as SIGNED bytes** (Intel SDM
Vol. 2).  In AT&T order `vpmaddubsw src2, src1, dst` the register slot is src1,
so IR `args[0]` must reach the register.  `commutative = true` selected the
`(Some(m0), _)` arm whenever `args[0]` was foldable — the common
`_mm512_maddubs_epi16(_mm512_loadu_si512(p), w)` shape — putting `args[1]` in
vvvv and the unsigned stream in r/m, i.e. computing `u(args[1]) * s(args[0])`.
Every lane product with a high bit set in either byte would be wrong.
**Reachability matters and is measured below (§9c.10.8): this arm is currently
unreachable from C, so SA-05 is a LATENT soundness defect, not a demonstrated
active miscompile.**  The register's own `S` grade was right not to claim `R`.

Rather than flip one boolean, **all 67 `emit_evex_binary_512` dispatch arms were
extracted and classified** (39 `true`, 28 `false`).  Exactly one was
asymmetric: `vpmaddubsw`.  The other 38 are genuinely symmetric — lane
add/sub-free arithmetic, saturating add, bitwise, integer min/max, `pavg*`
(`(a+b+1)>>1`), `pcmpeq*`, `pmaddwd`, the `pmul*` family and `psadbw` (`|a-b|`).
The 128-bit allowlist already excluded `pmaddubsw` and the 256-bit twin already
passed `false` with the hazard documented; only the 512-bit arm had drifted.

Folding the **right** (signed) operand is still legal and still happens through
the `(None, Some(m1))` arm, so the fix costs no instruction in the safe
direction.  A unit control (`maddwd512_still_folds_the_left_operand_...`) pins
that, so a blanket `false` cannot pass as a fix.

### 9c.10.3 SA-36 — found by the new gate, not by reading

The new cross-width gate immediately reported a **second** disagreement:
`pmaddwd` was `true` at 512 but `false` at 256 and absent from the 128-bit
allowlist.  The 256-bit comment justified it as "order-preserving … for the same
discipline as maddubs" — a rationale copied from the neighbouring arm that does
not apply: PMADDWD multiplies two **signed** word streams, so the products
commute.  The conservative flag bought no safety and cost the left-operand
memory fold.  Fixed at both 128 and 256.  This is a missed-optimization fix, not
a correctness fix, and it is labelled as such.

### 9c.10.4 SA-33 — fixed at the physical write, not by growing a name list

`emit_simd_op` armed `dirty_upper_ymm` from `format!("{:?}", op)` and a
`contains("256") || contains("512")` test.  Enumerating the dispatcher's 348
distinct variants showed **130** whose names carry no width digit.  Most are
128-bit SSE ops that correctly must not arm, but these write ymm/zmm and were
silently missed: `InsertI32x8`, `InsertI64x4`, `ExtractI32x8`, `ExtractI64x4`,
`PermutexvarEp32/64`, the four `Broadcast*` forms and the maskz insert/extract
family.

Adding those names to a list would reproduce the defect on the next variant.  **Also a latent defect, not a demonstrated C-observable one — see §9c.10.9.**
Instead the obligation is now armed where the wide register is **actually
written**, which is the discipline `avx_load_arg_to` already documents ("arm …
once, here, so no path can forget it"):

| choke point | covers | status |
|---|---|---|
| `avx_load_arg_to` | 256-bit scratch loads | pre-existing |
| `avx_store_dest_from` | 256-bit results | pre-existing |
| `evex_load_arg_to` | 256/512-bit scratch loads | **added** |
| `vec_claim_live_reg` | any ymm/zmm result home (both backends) | **added** |

Coverage was then argued **by helper, not by opcode**: every EVEX helper reached
from the dispatcher either loads through `evex_load_arg_to`, stores through
`evex_store_dest` (which claims `zmm0`), or claims its destination register
directly — verified for `emit_evex_insert_512`, `emit_evex_extract_512`,
`emit_evex_mem_broadcast_512`, `emit_evex_gpr_broadcast_512`,
`emit_maskz_insert_512`, `emit_maskz_extract` and `emit_maskz_set1_512`.  With
that, the `format!` proxy is redundant and was **deleted**, which also removes
one heap allocation per intrinsic call from a hot emitter (a partial SA-46 win).

**Superseded, 2026-11-29.**  The four choke points above still had to be the
only ways to write a wide register, and they were not: the argument staging of
a call loaded `%ymm` registers through four paths, none of which armed, and a
flag in emission order could not see a loop (a call emitted above the write of
the same round).  `dirty_upper_ymm` and every site that set it are gone.
`src/backend/x86_vzeroupper.rs` solves the state as a dataflow over the
finished text of each function, where a write is a line that names
`%ymm0..15`/`%zmm0..15` as its destination, whichever helper printed it
(`writes_upper`); the audit row keeps its assembly check (`vzeroupper` behind
the digit-less insert), and `test_11_source_claims_still_true` pins the reader
and the absence of the flag.

The rule is exact, not conservative-by-name: an **xmm** claim writes only the
low 128 bits (VEX/EVEX zeroes above) and must *not* arm, so
`vextracti32x4` into xmm correctly stays unarmed.  `narrow_register_claims_do_not_arm_vzeroupper`
pins both halves, so "arm on every claim" cannot pass either.

### 9c.10.5 The class gate (SA-45 / SA-49)

`tests/regression/check_simd_commutativity_agreement.py` parses all three
commutativity authorities and checks three things:

1. **54 asymmetric mnemonics** are never commutative at any width — the
   correctness half, carrying an explicit Intel SDM reason per name.  Without
   this a uniformly-wrong table would pass an agreement-only check.
2. **Symmetric** mnemonics keep their permissive flag at every width — the
   missed-optimization half, which makes the SA-36 fix permanent.
3. Any **other** mnemonic that disagrees across widths is still reported, so a
   newly added instruction cannot drift unnoticed.

It is **fail-closed on parse**: a missing anchor or an empty allowlist exits 2,
never PASS.  `test_check_simd_commutativity_agreement.py` adds 17 self-tests
including four mutation tests that reintroduce real defects.

**Non-vacuity, measured:** on a scratch copy with SA-05 reverted the gate reports
`pmaddubsw (512-bit) … ASYMMETRIC` and exits 1; on the delivered tree it reports
`PASS (86 operations, 139 width rows, 54 asymmetric + 2 symmetric pinned)`.
Mutation tests also confirm a `vpsubd`→`true` edit and an unlisted `vpmulld`
drift are both caught.

Wired into `.github/workflows/ci.yml` (frontend-c), `scripts/ci_local.sh` and
`.github/ci-lane-plan.json` (measured 0.041 s / 0.070 s, floored at 0.25 s each
per the plan's convention).

### 9c.10.6 Verification (all re-measured this round)

| Check | Result |
|---|---|
| `scripts/build_lccc_fast.sh` (fastbuild, 4 GiB swap active) | **rc=0, 0 warnings** |
| `cargo test --lib` strict (`debug-assertions` + `overflow-checks`) | **8526 passed, 0 failed, 10 ignored** |
| the four new SIMD contracts, by name | **4 passed** |
| `cargo clippy --all-targets -- -D warnings` | **rc=0, 0 warnings** |
| `check_simd_commutativity_agreement.py` | **PASS** — 86 operations, 139 width rows |
| its 17 self-tests | **OK** |
| `audit_census.py --check` | **PASS**, no metric grew (255 undocumented knobs vs 261 baseline) |
| `check_ci_lane_plan.py` | **PASS** (2958 s of gate cost, balance in tolerance) |
| `check_ci_gate_parity.py` | **PASS** (564 commands) |
| `check_ci_workflow_shell.py` | **PASS** (14 workflows) |
| `check_ci_shard_partition.py` | **PASS** (86 + 120 gates, disjoint) |
| `cargo fmt --all -- --check` | **rc=0, 0 diffs** |
| audit pack vs built LCCC, AVX-512 host | **15/15 PASS**, 0 skipped |

**Non-vacuity of the Rust contracts, measured.** With SA-05 and SA-33 reverted
in the working tree (`vpmaddubsw` back to `true`, both new arming sites removed),
the same four tests report **3 failed / 1 passed**:

```
maddubs512_never_folds_the_unsigned_stream_into_the_signed_slot ... FAILED
digitless_wide_evex_ops_arm_vzeroupper .......................... FAILED
narrow_register_claims_do_not_arm_vzeroupper .................... FAILED
maddwd512_still_folds_the_left_operand_because_it_is_symmetric ... ok
```

The fourth is the **control** and is *expected* to stay green: `vpmaddwd` at
512 bits was already `true`, so reverting SA-05/SA-33 must not disturb it.  A
mutation run where all four fail would mean the tests are coupled to the
fixture rather than to the defect.  The tree was restored from backup and the
fixes re-verified afterwards.

### 9c.10.7 SA-53 — why a `fixed` row did not protect SA-05 or SA-33

Both findings already had a driver row tagged **`fixed`** (`sa05`, `sa33_asm`),
and `sa33_asm` even asserts the exact property that was broken (a `vzeroupper`
ordered after the insert).  They stayed broken anyway.  The reason is not a weak
assertion:

**`check_audit_2026-11-08.py` was never run against the built compiler.**
`.github/workflows/ci.yml` ran `python3 -m unittest discover -s tests/simd`,
which executes `test_audit_pack.py::test_01_drivers_self_test` — the driver's
`--self-test` on *synthetic fixtures*.  So the pack validated **itself** on every
CI run and validated **the compiler** on none.  A `fixed` tag therefore had no
force at all, which is precisely the SA-53 finding ("no CI-wired intrinsic
coverage") showing up as a false green rather than as a missing test.

The driver is now invoked in the existing `codegen-a` SIMD step:

```
python3 tests/simd/check_audit_2026-11-08.py --lccc target/fastbuild/lccc --reference gcc-16
```

Measured cost **1.63 s** (max of 3), added to that step's `measured_s`
(5.27 → 6.90) rather than creating a new step, so the shard structure is
unchanged.  The asm/diag rows (`sa01_asm`, `sa03_asm`, `sa04_diag`, `sa13_asm`,
`sa33_asm`) need no host ISA and run on any runner; the runtime rows SKIP with an
explicit reason where AVX-512 is absent.  That SKIP behaviour is also why this
must not be the *only* guard for SA-05 — the new emitter-level unit contract
covers it on every host, including the ones where the runtime row skips.

**Measured on this host** (Intel Xeon, `avx512f avx512bw avx512vl` present, so
nothing skipped): **15/15 rows PASS**, `audit pack green (all controls and former
findings green)`, exit 0 — including the `sa05` *runtime* differential and
`sa33_asm`.

### 9c.10.8 Reachability measured — SA-05 is latent, and the `sa05` row is vacuous

The audit pack's `sa05` row is tagged `fixed` and runs a real AVX-512 runtime
differential on this host.  It was run against **two compilers built from this
tree**, differing only in the SA-05 boolean:

| arm | `sa05` | `sa05_ctl` | `sa33_asm` | driver exit |
|---|---|---|---|---|
| SA-05 reverted (`commutative = true`) | **PASS** | PASS | PASS | 0 |
| SA-05 fixed (`commutative = false`) | **PASS** | PASS | PASS | 0 |

A `fixed` row that passes on the *broken* compiler is not protecting anything.
The cause was then measured rather than assumed: **the guarded arm is never
reached.**  Compiling the reproducer and eleven further kernel shapes with both
compilers at `-O0`, `-O1` and `-O2` produced **byte-identical assembly** in every
case, and no shape emitted a memory-folded `vpmaddubsw` at all:

* load-then-consume in one block, `volatile` pointer source (the pack's shape);
* load in each arm of a branch, consume after the merge;
* load before a loop, consume inside (loop-carried);
* `__m512i` array element and global source;
* by-value `__m512i` parameter, and an eight-parameter spill shape.

The mechanism is structural: `emit_evex_load_512` ends in `evex_store_dest`,
which calls `vec_claim_live_reg(dest, "zmm0")`, and `evex_arg_mem` **refuses any
register-held value** (its slot may be stale).  Every 512-bit producer claims
`zmm0` the same way, so `evex_arg_mem(&args[0])` returns `None` throughout the
current pipeline.  Confirmed with a positive control: even the genuinely
commutative `_mm512_add_epi32` never emits a left-folded `vpaddd` from C — the
whole `(Some(m0), …)` family is presently unreachable, not just this arm.

**Conclusions, stated no stronger than the evidence:**

1. SA-05 is a **latent** wrong-code defect.  The flag is objectively wrong and
   disagrees with both twins, but no C input reaches it today.  It is fixed
   because it is one carrier-frame change (SA-34) away from being live: the
   moment 512-bit values stop being register-claimed, the fold becomes
   reachable and the swapped roles become silent wrong code.
2. The **unit contract is the effective guard**, not the C row.  It constructs
   the slot-homed/unclaimed state directly, so it exercises the arm the
   frontend cannot currently produce, and it was measured to go red when the
   boolean is reverted (§9c.10.6).
3. The `sa05` driver row is **vacuous for this defect** and is recorded as such
   rather than counted as coverage.  This is an SA-53-class lesson: a runtime
   row is only coverage if it is shown to fail on the broken compiler.  Wiring
   the driver into CI (§9c.10.7) is still necessary — it makes the *other* rows
   load-bearing — but it does not by itself cover SA-05.

### 9c.10.9 SA-33 reachability measured — also masked in the tested C shapes

A third compiler was built with **only** SA-33 reverted (the original
`format!("{:?}")` proxy restored, both new arming sites removed) and compared
against the delivered one on the digit-less shapes the finding names:

| shape | before | after | asm |
|---|---|---|---|
| `_mm512_inserti32x4` on by-value `__m512i`/`__m128i` params (the pack's `SA33_TU`) | `vzeroupper` present | present | identical |
| `_mm512_permutexvar_epi32` on by-value params | present | present | identical |
| permutexvar on two `_mm512_loadu_si512` results, no vector params | present | present | identical |
| permutexvar returning directly, no vector params | present | present | identical |

`sa33_asm` reports **PASS on both compilers**.  So in these functions the
obligation is already armed by another path before the epilogue is emitted —
`dirty_upper_ymm` has eight further writers across `prologue.rs`, `memory.rs`,
`calls.rs` and `intrinsics.rs` (wide parameter pre-store, inline memcpy/memset
chunk loops, the 256-bit load/store helpers), and any function that materializes
a 512-bit value has already passed through one of them.

**Honest classification.** SA-33 is a real defect in the *rule* — a digit-less
variant genuinely cannot arm the proxy, and the unit contract
`digitless_wide_evex_ops_arm_vzeroupper` was measured **red** with the proxy
restored (§9c.10.6) — but no C input tested here makes the missing arm observable,
because a second writer covers it.  The fix removes the dependence on that
coincidence: coverage now follows the register written, so it survives a change
to any of the other eight writers.

**Programme-level lesson (applies to SA-05 and SA-33 alike).** Both were filed as
`P0 wrong code` / `P1` from source reading alone, and both turn out to be masked
by a *different* invariant elsewhere in the backend.  That is exactly why §9c.0
grades them `S` and demands a reproducer first.  Two of this round's most useful
outputs are therefore negative results: the `sa05` and `sa33_asm` driver rows do
**not** fail on their own broken compilers, so neither row is coverage for the
finding it names.  The unit contracts are, and they are mutation-proven.  Any
future SA row promoted to `R` must record a differential that actually goes red
on the pre-fix compiler, not merely green on the post-fix one.

### 9c.10.10 CI red-team: the first run found a real regression I introduced

Run `42529363629` reported two red jobs.  Both were diagnosed to the exact step
with `gh api …/actions/jobs/<id> --jq '.steps[]|select(.conclusion!="success")'`
and reproduced locally before being touched.

**(1) `Frontend (shard a)` step 80, `check_sse2_i32_product.py` — a genuine bug in
my own fix.**  `deny-then-sse1: SSE2 denial escaped: set()`.  The empty set is the
tell: the assertion is `simd_ops - allowed or re.search(r'\b[vyz]mm\d+\b|^\s+v[a-z0-9]+\s', …)`,
so the *second* clause fired.  The matched text was **`vzeroupper`**, in a
`-mno-sse2 -msse` translation unit that contains no `%ymm`/`%zmm` at all.
Confirmed by A/B: the SA-33-reverted compiler emits **0**, the delivered one
**1**.

Root cause: arming was deliberately made broad ("any ymm/zmm claim or scratch
load, so no writer can forget it"), but `dirty_upper_ymm` was consumed as if it
were also a *permission*.  It is only an **obligation**.  Emitting `vzeroupper`
without AVX is an illegal instruction, not a slow one.

Fix at the correct boundary — the three flag-gated **emission** sites now require
`self.isa.avx` as well (`prologue.rs` epilogue, `calls.rs` before-call,
`returns.rs` sibcall).  `state.rs` is backend-agnostic and has no ISA view, so
guarding the arming there was not possible; guarding emission is also the
fail-closed choice, because it holds no matter which of the ten writers armed the
flag.  `memory.rs`'s site is inside an explicit `vex` YMM copy and needed no
change.  Gate now **rc=0**, all six denial arms PASS.

**(2) `Codegen (shard a)` step 16, the SIMD block — three `test_audit_pack.py`
failures, all consequences of the fixes, plus one pre-existing race.**

| failure | cause | resolution |
|---|---|---|
| `test_11_source_claims_still_true` (`format!("{:?}", op)`) | the test pinned SA-33's **defect** as S-evidence; fixing SA-33 deletes it | replaced with the post-fix invariants (both arming sites) **plus** `assertNotIn` on the old proxy and on `"vpmaddubsw", false`, so a revert now fails instead of passing |
| `test_12_register_is_complete` (`58 != 54`) | my §9c.10.1 status table used `\| SA-03 \|` cells, which match the register-row grammar `^\| (SA-\d\d) \|` | bolded the four IDs in the *status* table; register rows back to exactly 54 unique |
| `test_real_timeout_terminates_pipe_inheriting_descendant` (`'R' != 'Z'`) | **pre-existing race**, unrelated to this work: it read `/proc/<pid>/stat` once, immediately after `run()` returned, and required `Z`. SIGKILL is asynchronous, so under load the victim is legitimately still `R` | poll to a 10 s deadline and accept either terminal outcome (reaped → entry gone, or `Z`). The contract is "did not survive", not "is a zombie this instant" |

The third one is exactly the class of pre-existing defect this programme is
supposed to burn down: a gate that fails on machine load rather than on a
compiler defect.  It reproduced deterministically while a build was running and
passes after the fix under the same load.

After the fixes: **41/41 SIMD python tests OK**, audit pack **15/15 PASS**,
commutativity gate **PASS** + **17** self-tests OK, `check_sse2_i32_product.py`
**rc=0**, fastbuild **rc=0 / 0 warnings**.

### 9c.10.11 SA-36 had a SECOND, load-bearing half — the first fix was inert

`src/backend/x86/codegen/intrinsics.rs` was not the only place that classified
`vpmaddwd`.  `memfold_consumer_256`
(`src/backend/stack_layout/copy_coalescing.rs:2600`) is the **admission
authority**: it decides whether a commuted load-fold may be placed on args[0] at
all.  It read:

```rust
// pmaddubsw is not commutative: vvvv is unsigned u8, r/m is signed i8,
// so swapping the operand roles changes the products.
O::VecMaddubsU8x32 | O::VecMaddwdI16x16 => Some(false),
```

The comment reasons about **maddubs only**, then pins **both** ops.  `vpmaddwd`
multiplies two *signed* word streams — symmetric — so this withheld a legal fold
from every 256-bit `pmaddwd`, exactly as the emitter table did at 512.  Fixing
only the emitter left the optimization **inert**: an emitter flag can never
create a fold that the admission gate refuses.

Both arms are now split, keeping the mixed-signedness rationale on maddubs:
`VecMaddwdI16x16 => Some(true)`, `VecMaddubsU8x32 => Some(false)`.  Pinned by
`maddwd_admits_both_fold_positions_but_maddubs_only_the_signed_one`.

**The lesson is structural, so the gate grew a fourth layer.**  Three layers
could agree while a *fourth* authority disagreed, and the old gate could not see
it.  `check_cross_layer` now parses the admission arms by **brace-depth
counting** (so `=>` and `|` inside a body cannot mis-pair) and cross-checks
**78 admission rows against 59 emitter arms**, mapping IR names to mnemonics
(`VecAddF32x16` → `vaddps`) and skipping ops that lower to multi-instruction
sequences with no single mnemonic.  Current result: **86 operations, 139 width
rows, 54 asymmetric + 2 symmetric pinned, 78 admission rows cross-checked**,
with **27** self-tests OK.

Ten of those tests cover the new layer and its parser.  The important ones
guard the *scanner itself*: `_brace_arms` counts braces without lexing string
literals or comments, so a stray `}` could in principle end an arm early and
pair it with a later arm's emit call — the exact failure the first greedy
regex produced (`LoadI32x4` → `vaddpd`).  `parse_emitter_op_flags` therefore
asserts an invariant **on the real file**: a Load/Store/Const op can never map
to an arithmetic mnemonic, and if one does it raises `ParseError` instead of
printing a trustworthy-looking table.  Four self-tests prove that invariant
goes red (the historical mispairing, eight Store/Const × arithmetic
combinations, a legitimate `vmovdqu` still accepted, and the real tree clean).  Non-vacuity: reverting the admission arm alone turns the gate
**red**, naming `VecMaddwdI16x16 (vpmaddwd)` in both directions.

**Verification with tools, on this host (AVX-512F/BW/VL):**

| check | result |
|---|---|
| runtime lanes, adversarial data (extremes, sign mixes, saturation) | LCCC, GCC 16.2, Clang 23.1.5 all `ALL-LANES-OK` |
| valgrind 3.19.0, static | LCCC **0** invalid read/write/free; 11 glibc `_IO_cleanup` false positives — **GCC byte-for-byte the same count**, none inside the kernels |
| GDB 18.1 | both kernels breakpointed, normal exit |
| objdump / readelf (binutils 2.47) | operand roles read back from the encoding |
| SSE1 denial TU | **0** `vzeroupper` (x86-64 and i686) |

**A hypothesis tested and REFUTED.**  i686 `-mavx2` emits `%ymm` writes with no
`vzeroupper`, which looks like a transition penalty.  GCC 16.2 and Clang 23.1.5
emit **the same** `vpaddw; ret` without `vzeroupper`, so LCCC matches both
references — **not a defect**.  i686 additionally has **zero**
`vec_claim_live_reg` callers, so SA-33 is inert there by construction; its
`dirty_upper_ymm` writers arm only on real wide writes
(`width != VectorRegWidth::Xmm`).

**Reachability, proven structurally rather than by trying shapes.**  My first
kernels used `_mm256_madd_epi16`, which lowers to `IntrinsicOp::Pmaddwd256` — a
*different* op that never consults `memfold_consumer_256`.  `VecMaddwdI16x16` is
produced **only by the vectorizers**, and there are exactly **three** producers:

| producer | args[0] | is it a load? |
|---|---|---|
| `src/passes/vectorize.rs:15689` | `vshort` (result of `VecMaddubsU8x32`) | no |
| `src/passes/vectorize_strided_i32_reduce.rs:1630` | `raw_tbl` (`VecConstI8x32`) | no |
| `src/passes/vectorize_strided_i32_reduce.rs:1965` | `mask_tbl` (`VecConstI8x32`) | no |

The only other mentions of the variant are the enum declaration, purity/class
lists, regalloc tables, and `names_to_op` — which is **test-only** (defined
inside the `cfg(test)` module at `src/ir/intrinsics.rs:3298`, no production
callers), so there is no IR-text ingestion path either.  Since a commuted
load-fold requires a load in args[0], the newly permitted position is
**unreachable from C today**.  This is an exhaustive producer census, not a
failed attempt to find a shape.

So the admission fix is a *latent* rule repair exactly like SA-05 and SA-33:
it stays **S**, and is **not** a demonstrated runtime win.  It is still the
right change — the rule now states the SDM's truth, and the new cross-layer
gate means the first producer that ever puts a load in args[0] gets the fold
instead of silently losing it.

**A wrong test I caught before drawing a conclusion.**  My first kernel read
`pmaddwd` results as 16-bit lanes; it "failed" identically on LCCC, GCC and
Clang.  Three agreeing compilers is evidence about the *test*, not the
compiler: `pmaddwd` produces **32-bit** dword lanes.  Corrected, all three pass.

**Tool availability, stated honestly.**  GDB 18.1, objdump/readelf/nm
(binutils 2.47) and valgrind 3.19.0 are in use.  **pahole and objtool were not
obtainable**: pahole needs elfutils `libelf`/`libdw` headers, absent from the
image (`apt` has no `libelf-dev`/`libdw-dev`), and objtool is not in the cache's
`kernel-relocs` archive (only `bin/relocs`).  Neither is load-bearing for this
diff — it changes no struct layout and no ORC/unwind metadata — but the gap is
recorded rather than silently skipped.

### 9c.10.12 "No cycles left behind": measured, and a NEW performance defect found

Two questions were still open for SA-33: does the broadened arming *cost*
anything in AVX builds, and is the delivered code actually fast?  Both were
measured on this host (AVX-512F/BW/VL), not reasoned about.

**(a) Over-arming cost: none — LCCC emits *fewer* `vzeroupper` than both
references.**  An 8-function AVX2+FMA corpus (vector arithmetic, reductions,
FMA, a scaling loop) at `-O2` and `-O3`:

| compiler | `-O2` | `-O3` | total |
|---|---|---|---|
| LCCC (delivered) | 1 | 1 | **2** |
| GCC 16.2 | 4 | 7 | 11 |
| Clang 23.1.5 | 2 | 2 | 4 |

So the arming change leaves no extra `vzeroupper` behind.  (Whether LCCC emits
*too few* is a separate question; §9c.10.11 shows the leaf-function case matches
both references exactly.)

**(b) A real, previously unrecorded performance gap — `v8` locals are
memory-homed across calls.**  Reproducer: `a = f1(a, b)` 200 000 times, `f1` a
`noinline` one-instruction `vfmadd132ps`, best-of-20 `rdtsc`:

| compiler | cycles / 200k calls |
|---|---|
| LCCC | **2 391 394** |
| GCC 16.2 | **518 964** |

**4.61× slower.**  `f1` itself is **byte-identical** (`vfmadd132ps %ymm1, %ymm0,
%ymm0; ret`), so the entire gap is in the **caller**.  GCC's loop is
`call f1; sub $1,%eax; jne` — it keeps both vectors in registers across the call
by interprocedural clobber analysis.  LCCC's loop body is 20 instructions:

```asm
vmovdqu (%rax),%ymm0
lea    -0x81(%rbp),%rax
and    $0xff…e0,%rax          # re-derive the 32-byte-aligned address
vmovdqu (%rax),%ymm1
call   f1
lea    -0xc1(%rbp),%rax
and    $0xff…e0,%rax
vmovdqu %ymm0,(%rax)          # store result to slot S
lea    -0xc1(%rbp),%rax       # SAME address, recomputed
and    $0xff…e0,%rax
vmovups (%rax),%ymm3          # reload slot S immediately
lea    -0x41(%rbp),%rax
and    $0xff…e0,%rax
vmovups %ymm3,(%rax)          # copy S -> S'
```

Three separable defects, in increasing order of fix size:

1. **Redundant address recomputation.** The second `lea`+`and` re-derives a
   value `%rax` already holds, with no intervening write to `%rax`.  Two
   instructions per iteration, pure waste.
2. **Store→reload of the identical slot.** `vmovdqu %ymm0,(%rax)` followed by
   `vmovups (%rax),%ymm3` is a register copy plus a ~6-cycle store-forwarding
   stall; it should be `vmovaps %ymm0,%ymm3` or coalesced away.
3. **Root cause: over-aligned vector slots are addressed *indirectly*.** The
   32-byte-aligned home is reached via `lea`+`and` into a scratch register
   instead of a direct `off(%rsp)`.  That is why the existing slot peepholes
   never fire: `fold_save_reload_roundtrip`
   (`src/backend/x86/codegen/peephole/passes/spill_deref.rs:692`) begins with
   `let Some((n, base)) = parse_slot(mem_str) else { … continue }`, and `(%rax)`
   is not a slot — so every slot-based pass declines the whole shape.

**Decision: recorded, not fixed in this PR, with the reason stated.**  (1) and
(2) are downstream symptoms; fixing them textually would paper over (3), and
(3) is a frame-layout change (realignment discipline for over-aligned vector
homes) that touches every supported architecture's prologue and every
`param_home` contract.  Landing that on top of an already-green SIMD audit PR
would put the whole delivery at risk for a shape unrelated to the SA register.
It is entered here with a reproducer, measurements and anchors so the next
round starts from evidence instead of a hunch.  It is **not** claimed as fixed,
and it is **not** one of the 54 register rows.

**Artifact:** `tests/simd/vector_home_call_loop.c` — the reproducer above,
warning-free under fourteen GCC warning flags, no UB (unsigned timestamp
wraparound, fully initialised load, no correctness assertion because it
measures).  Re-run on this host: LCCC **2 384 374** vs GCC 16.2 **503 944**
cycles / 200 000 calls = **4.73×**.  `f1` is byte-identical between them, so
the ratio is entirely caller overhead.

### 9c.10.14 FIXED: the vector reload round-trip — measured −40%, and the hypothesis that failed

§9c.10.12 recorded the gap and three candidate causes.  Before writing any
compiler code, each candidate was **priced** by hand-patching the emitted
assembly of `tests/simd/vector_home_call_loop.c`, assembling, and timing it
(best-of-20 `rdtsc`, 200 000 calls, this AVX-512 host):

| variant | loop instrs | cycles | vs baseline |
|---|---|---|---|
| v0 baseline | 16 | 2 374 298 | — |
| v1 drop the duplicated `leaq`+`andq` only | 14 | 2 401 392 | **+1.1% (no gain)** |
| v2 v1 + store→reload forwarding | 14 | 1 425 636 | **−40.0%** |
| v3 v2 + copy-propagation retires the dead spill | 10 | 1 338 942 | **−43.6%** |
| v4 v3 + direct call instead of `@PLT` | 10 | 1 331 694 | −43.9% |

**The obvious hypothesis was wrong.**  Removing the redundant address
arithmetic — two instructions per iteration, the thing that *looks* wasteful
— buys nothing: the ALU work is hidden by the out-of-order engine.  What
costs is the **store-to-load forwarding stall** on the loop-carried
dependency chain.  Without this measurement the effort would have gone into
a CSE pass that shipped a 0% win.

So the fix is `aligned_vector_reload::forward_aligned_vector_reload`
(`src/backend/x86/codegen/peephole/passes/aligned_vector_reload.rs`), run in
phase 2 **before** copy propagation so the register copy it creates lets the
existing copy-propagation and dead-store passes retire the orphaned spill in
the same round — that is how v2's −40.0% becomes v3's −43.6% without writing
a dead-store pass.

**Why a new pass instead of extending `global_store_forwarding`.**  That pass
keys mappings by a literal `off(%rbp)` offset and models GP families plus the
*scalar-FP* XMM sizes; its `MoveSize`/`RegHomes` invariants are woven through
~2800 lines that assume a ≤64-bit value.  This shape is indirect-addressed
and whole-register.  Widening those invariants would put every existing
store-forwarding decision at risk; a separate walk whose whole state is
provable from the instructions it just seen is auditable in one sitting.

**Design: canonical frame keys, not register identity.**  The tracked
address is `(disp, align)` relative to `%rbp`, established by
`leaq K(%rbp), %r` and refined by `andq $-A, %r`.  That is what lets the
reload fire even though `%rax` was re-derived in between — the failure mode
a register-identity analysis would miss.  `%rbp` needs no frame-pointer
proof: anything that could change it is not a recognised form and clears the
state, and `leave` (which changes `%rbp` without naming it) is rejected
explicitly.  `%rsp` is refused as a key base and as a tracked destination
because it moves implicitly.

**Blunt invalidation is the safety argument.**  A pending store survives only
across the address idiom, inert directives/nops, and a reload it just
forwarded into a *different* vector register.  Every other line — call,
label, branch, `ret`, unknown store, ALU op, inline asm, data directive —
clears everything.  "The source register is intact" and "nothing wrote that
memory" are therefore true by construction, not by a clobber analysis that
could be wrong.  The driver pins inline-asm and volatile regions at
`passes/mod.rs:683-684`, **before** phase 2 at `:1782`, so those arrive as
`pinned` and clear the state too; that ordering was verified in the source,
not assumed.

**Width and encoding class.**  A load *no wider* than the store forwards,
with the source re-viewed at the load's width (`%ymm0` → `%xmm0`), because a
narrower load at offset 0 reads exactly the low bytes of the stored
register.  A wider load is refused.  The encoding class must match: a
legacy-SSE 128-bit load preserves the upper YMM bits while a VEX-128 load
zeroes them, so mixing classes would change the destination's upper half.
The emitted instruction reuses the **load's own mnemonic** in register form
— the smallest possible semantic delta, needing exactly the ISA feature the
load already needed.

**No cycles left behind in the compiler either.**  All pass state is `Copy`
(`VecReg` is a (width, index) pair, not a `String`), the mnemonic is interned
as a `&'static str` from the table rather than copied, and the only
allocation is the one `format!` that builds a replacement that has already
passed every filter.  `check_peephole_alloc_before_filter.py` **PASS**.

**Placement was itself measured and corrected.**  The first version ran the
fold in phase 2, which left the register copy it creates unpropagated: the
post-global cleanup loop re-runs the GP passes but *not*
`propagate_vector_copies` / `eliminate_dead_vector_copies` — those live in the
phase-1 fixpoint (`passes/mod.rs:1412`, `:1421`).  Moving the fold into that
fixpoint immediately before `vector_copy_prop` makes the existing propagator
rewrite the consumer in the same iteration (`vmovups %ymm3, (%rax)` becomes
`vmovups %ymm0, (%rax)`), with **zero new pass invocations**.  The alternative
— duplicating vector cleanup into phase 2b — was rejected: the source records
that an earlier *ungated* re-run there caused interaction miscompiles.

**Final measurement, shipped placement.**  Single binary, toggling only
`CCC_PEEPHOLE_SKIP=aligned_vec_reload`, six **interleaved** rounds so machine
drift cannot bias one arm:

| statistic | pass off | pass on | delta |
|---|---|---|---|
| best-of-6 | 2 803 904 | 1 728 838 | **−38.3%** |
| median | 2 869 782 | 1 780 395 | **−38.0%** |

The two statistics agreeing within 0.3 points is the reason to trust this
number: a single timed run of this loop drifted between 2.37 M and 2.87 M
cycles across the session, so any one-shot percentage quoted from it would
have been noise.

**Remaining headroom, priced but not claimed.**  After propagation the loop
still carries a dead `vmovups %ymm0, %ymm3` and the now-orphaned spill store.
Hand-removing both gives 1 695 212 cycles against 1 807 036 for the same
assembly at that time (**−6.2%** further).  They survive because
`eliminate_dead_stores` keys on a literal slot offset and this store is
indirect `(%rax)` — the same root cause as §9c.10.12 defect 3.  That is a
frame-layout question, recorded rather than forced.

**GitHub CI on the delivered head: all green** — 23 successful check-runs,
3 skipped, **0 failures**; the `CI` workflow 19/19.  The steps that exercise
this change all passed: *Build and package compiler*, *Clippy*,
*Assertion-enabled units and corpus* (the 42 unit tests under debug
assertions and overflow checks), *Codegen and runtime contracts (shard b)*
including both new gate steps.

**Tests.**  42 Rust unit tests in the pass module (every refusal, both
encoding classes, all three widths, narrowing, self-reload, two readers,
`i64::MIN` mask, 20-digit displacement, unbalanced parens, idempotence, empty
input); `tests/simd/aligned_vector_reload_diff.c` — 11 differential kernels
whose checksums must match GCC 16.2 and Clang 23.1.5, warning-free under
fourteen GCC flags; `tests/simd/check_aligned_vector_reload.py` + 26
self-tests, a structural gate with an `--expect-defect` mode that proves it
goes red on a pre-fix compiler.

### 9c.10.15 Found while testing: `_Alignas` may silently REDUCE alignment (open)

Writing the differential test for §9c.10.14 uncovered a **frontend
conformance defect unrelated to SIMD**.  C11 6.7.5p3 makes it a constraint
that an alignment specifier shall not be less strict than the type requires,
so a diagnostic is mandatory.  Measured on this host:

| source | GCC 16.2 | Clang 23.1.5 |
|---|---|---|
| `_Alignas(1) double d;` | **error** | **error** |
| `_Alignas(4) double d;` | **error** | **error** |
| `struct S { _Alignas(1) double d; };` | **error** | **error** |
| `typedef double D; _Alignas(4) D d;` | **error** | **error** |
| `double d __attribute__((aligned(1)));` | accepted | accepted |
| `_Alignas(0) double d;` | accepted | accepted |
| `_Alignas(1) _Alignas(8) double d;` | accepted | accepted |
| `_Alignas(8) _Alignas(1) double d;` | accepted | accepted |
| `_Alignas(1) char c;` | accepted | accepted |
| `_Alignas(1) double d __attribute__((aligned(8)));` | **error** | **accepted** |

LCCC accepts every row, including the four both references reject.

Two facts make this more than a one-line check.  First, the **GNU attribute
is allowed to reduce alignment** and both references accept it, so the fix
must not diagnose that spelling — but LCCC's parser merges both into one
`Declaration::alignment` with `.max()`
(`src/frontend/parser/declarations.rs:2412` for `_Alignas`, `:2422` for the
attribute), so the provenance is gone by the time sema sees it.  Second, the
last row shows **GCC and Clang disagree** when an attribute raises the
effective alignment back above the natural one: GCC checks each `_Alignas`
specifier, Clang checks the effective alignment.

The rule both agree on is "the max of the `_Alignas` specifiers must be at
least the natural alignment, and `_Alignas(0)` has no effect".  A single
provenance bit plus a check of the merged alignment in sema
(`src/frontend/sema/analysis.rs:1988`) reproduces Clang's column exactly and
differs from GCC only on the row where the two already disagree.

**Why it is not in this PR.**  `parsed_alignas` is taken, saved, restored and
merged at **47 sites** across four parser files, and one of those sites
carries a comment recording a previous leak bug of exactly this kind
(`declarators.rs:1067`).  Threading provenance through them is a frontend
refactor whose blast radius is every declaration in the language; bundling
it with a measured codegen win would put the whole delivery at risk.  It is
recorded here with the full reference matrix so the next change starts from
evidence.

## 9c.10 Closure of SA-10 and SA-11 (delivered, measured)

Both findings are closed in the same PR that carries this section.  Each row
below is a claim about the DELIVERED tree, with the command that shows it.

### SA-10 — lane-mask select must be target-invariant

Closed.  The 128-bit path canonicalises a non-per-bit mask to its sign lane at
every ISA level before the select, so `_mm_blendv_ps`/`_mm_blendv_pd` mean the
Intel sign-bit contract whether the target takes the SSE4.1 `blendvps`, the
VEX `vblendvps`, or the SSE2 `andps/andnps/orps` fallback.

    bash tests/regression/check_blendv_lane_semantics.sh --lccc <lccc> --reference gcc-16
      ok 10 rows invariant between -msse4.1 and -mavx
      ok all 16 mask-class rows match the independent sign-bit model
      ok 28 rows match gcc-16 (controls included)

Non-vacuity is measured, not assumed:
`check_blendv_lane_semantics.sh --lccc tests/regression/blendv_prefix_standin.sh
--expect-defect` drives the pre-fix lowering and must be red.

### SA-11 — the three FMA3 digit permutations must all compute `a*b+c`

Closed on BOTH backends and at ALL THREE widths.  One role table
(`x86_common::fma_role_order`) is the sole authority; `132/213/231` now place
`a`, `b`, `c` in three different operand positions instead of one.

The store half of the bug is worth recording because it was invisible to any
mnemonic-level test: the emitter chose the right permutation and then STORED
the wrong register.  213 writes `%ymm1` and 231 writes `%ymm2`, but
`avx_store_dest` / `evex_store_dest` hard-coded `%ymm0`/`%zmm0`, so the store
published a stale operand:

    vfmadd213ps %ymm2, %ymm0, %ymm1     # result lands in ymm1
    vmovdqu     %ymm0, (%rax)           # ... but ymm0 (= a) is stored

Measured, isolated case (`a=3,b=5,c=7,d=9`, owed `22 46 80 122`): 213 returned
`3 5 7 9`.  Third instance of the same shape at 512 bits (owed `5.0`, returned
`1.0`, 16 of 16 lanes wrong).

Coverage delivered, all executed:

| width | spellings | lanes | how |
|-------|-----------|-------|-----|
| 128 ps/pd | 6 | 18 | `check_fma_digit_permutation.sh` (126 rows total) |
| 256 ps/pd | 6 | 36 | same gate, `-mavx2` |
| 512 ps/pd | 6 | 72 | same gate, `-mavx512f` when the host has it |
| i686 128/256 | 12 | 42 | `check_i686_fma128.sh`, static i386 ELF executed natively |

The i686 half is the reason this section exists at all: the backend's 128-bit
arm was MISSING, so `_mm_fmadd_ps` with `-m32 -mavx -mfma` did not compute
anything — the compiler panicked (`reject_value_form`).  A compile-only gate
would have caught the panic; only execution catches the placement.  The gate
therefore runs a third leg that executes the PRE-FIX placement and fails if it
ever reports zero wrong lanes.

Three further defects were found and fixed while making the i686 path
reachable, each a prerequisite rather than a side quest:

* `F::Fma` and `F::F16c` were derived from `X86Isa` fields that are
  permanently false on i686, so `__FMA__`/`__F16C__` were announced while every
  FMA intrinsic was rejected and `(float)_Float16` silently took the software
  conversion path.  One `vex128` predicate now feeds all four VEX families.
* `emit_avx_store_dest`/`evex_store_dest` gained a `_from(dest, src)` sibling;
  the fixed-register form survives for the ~40 emitters that really do leave
  their result in `%ymm0`/`%zmm0`.
* The 128-bit i686 store keeps its legacy `movdqu` encoding.  This is NOT a
  missed optimization: the SSE/AVX transition penalty needs a dirty upper
  state, which only a 256/512-bit write creates, and VEX.128 zeroes the uppers
  — so no penalty exists.  Measured anyway, 2M iterations, best of three:
  2 509 152 / 2 533 016 / 2 557 952 cycles legacy vs 2 538 018 / 2 567 008 /
  2 567 160 VEX, i.e. inside noise.  A VEX-only helper would also be wrong for
  the SSE-only callers, where a VEX prefix is an illegal instruction.

Evidence for the store fix at 512 bits (the widest case), executed:

    pre-fix 213: 16 of 16 lanes wrong (lane0 got 1.0 want 5.0)

and after the fix, `emit_evex_store_dest_from(dest_ptr, dst)`:

    vfmadd132ps %zmm1, %zmm2, %zmm0 / vmovdqu64 %zmm0, (%rax)
    vfmadd213ps %zmm2, %zmm0, %zmm1 / vmovdqu64 %zmm1, (%rax)
    vfmadd231ps %zmm1, %zmm0, %zmm2 / vmovdqu64 %zmm2, (%rax)

## 9c.11 Byte-search loop → `memchr` (2026-11-11, branch `arena/96b29914-lccc`)

`tests/bench/k_memchr.c` is the shape every C library writes by hand:

```c
for (size_t i = 0; i < n; i++) if (p[i] == c) return p + i;
return 0;
```

Clang's `LoopIdiomRecognize` turns it into a libc `memchr`, which compares 16 or
32 bytes per step; GCC never does, and this compiler did not either.  The kernel
benchmark said exactly that: 1.251 ms (LCCC) vs 1.243 ms (GCC 16.2) vs 0.087 ms
(Clang 23.1.5).

### 9c.11.1 The transformation

`loop_idiom` now emits, in the loop's preheader:

```
%r  = call memchr(%base, (int)(unsigned char)%needle, %n)   ; assume_library
%hit = icmp ne %r, 0                                        ; ty = size_t's int width
      condbr %hit, %found_arm, %exit_arm
```

and keeps both arms: the found arm returned `base + i`, which is *exactly* the
call's result, so every use of that value (instruction operands, phi inputs on
the kept edge, terminator operands) is replaced by `%r`.  The three loop blocks
are then deleted and their phi edges pruned.  This is deliberately **not** any
arm reconstruction: the arms already exist, they already terminate the function
the way `memchr` does, and only their data flow changes.

### 9c.11.2 Proof obligations (each has its own bail diagnostic)

| obligation | why |
| --- | --- |
| exactly `{header, body, latch}`, one preheader branching unconditionally into the header, one exit | the rewrite deletes exactly three blocks |
| header = `phi(0 from preheader, step from latch)` + one `Ult` against a loop-invariant bound | `Ult` is the `size_t` relation; the trip count is the byte count |
| bound width == `target_int_ir_type().size()` | `memchr`'s third parameter *is* `size_t` |
| body: one `U8` load through the GEP at `base + IV`, one `Eq` against that load, nothing else | no store/call/atomic may be reordered across a library scan |
| the load index is the IV through `Copy` and **non-narrowing** casts only | see 9c.11.3 |
| needle: constant in `-128..=255` (masked to a byte) or a `U8` value defined outside the loop | `memchr` compares `unsigned char`; values get an explicit `Cast U8 -> I32` |
| found arm = `base + IV`, exit arm = constant, both single-predecessor | no phi has to be rebuilt |
| no loop value is used outside the loop, instructions *and* terminators | the deleted blocks must not leave dangling operands |
| no found-arm value outside its value-preserving `Copy`/same-width-`Cast` chain is used outside the arm or in a terminator | the arm is rebuilt; anything else it defined would dangle |

### 9c.11.3 Red-team findings (all fixed in the same series)

1. **Narrowing index cast — miscompile, measured.** `operand_is_iv` followed
   `Cast` chains without a width check, so

   ```c
   for (size_t i = 0; i < n; i++) if (p[(unsigned short)i] == c) return p + i;
   ```

   was rewritten.  The loop reads `p + (i mod 65536)`; `memchr` scans `p[0..n)`
   linearly, and the load address is discarded by the rewrite.  With N = 70000
   and the only needle at 65539:

   | compiler | result |
   | --- | --- |
   | LCCC (before) | 65539 |
   | GCC 16.2 | -1 |
   | Clang 23.1.5 | -1 |

   Fixed by requiring `to_ty.size() >= from_ty.size()`; a same-width
   reinterpret (`U64 -> I64`, the ordinary index cast) and a widening cast are
   exact in two's complement, hence address-identical, and stay accepted.
   `tests/regression/loop_idiom_memchr_trunc.c` pins both behaviours.

2. **i686: internal compiler error on a pointer `Cmp -> Select`.** The fused
   emitter asserted `cmp_ty.is_integer()`; on i686 a pointer is a full 32-bit
   unsigned integer (`IrType::Ptr` shares `cmpl` with `I32`/`U32`), so
   `p = memchr(...); return p ? p : 0;` and plain `a == b ? a : b` aborted the
   compiler.  Ptr is now accepted.  `tests/regression/i686_cmp_select_ptr.c`
   compiles and runs the matrix as a freestanding i386 ELF.

3. **i686: `CCC_NO_FUSED_CSEL` was a no-op.** `supports_fused_cmp_select()`
   returned a hard-wired `true`, so the documented kill switch never reached
   the shared detection code — an A/B bisect of this fusion compared a build
   against itself.  Verified with a temporary probe (fused path entered by
   default, skipped with the variable set), then with the corpus test.

4. **The post-call null test used `ty: Ptr`.** The IR compares pointers at the
   target's integer width with an `I64` null image; dumping
   `int f(int *p) { return p != 0 ? 1 : 2; }` shows `Cmp { ty: I64, rhs:
   Const(I64(0)) }` on x86-64 and `ty: I32` on `-m32`.  Emitting `ty: Ptr`
   was off-convention; it is now `ty: size_t`'s integer width, and the emitted
   `testq %rax, %rax` / `cmpl $0, ...` is unchanged.

### 9c.11.4 Measurements (`-O2`, best of 9 x 1000, host x86-64)

| build | ms |
| --- | --- |
| LCCC with the idiom | **0.059** |
| LCCC, `CCC_NO_MEMCHR_IDIOM=1` | 2.540 |
| GCC 16.2 | 2.468 |
| Clang 23.1.5 | 0.173 |

43x over this compiler's scalar loop, 42x over GCC, 2.9x over Clang.  The
kernel-suite geomean vs GCC moved 0.824x -> 0.981x; no row regressed (the
`memchr` row is the entire delta).

### 9c.11.5 Multi-target evidence (`-O2 -S tests/bench/k_memchr.c`)

| target | emitted | `size_t` argument | checked |
| --- | --- | --- | --- |
| x86-64 | `call memchr@PLT` | `movl $8192, %edx` | `objdump`, runtime |
| i686 | `call memchr@PLT` | `movl $8192, 8(%esp)` (one slot) | `readelf -h` (ELF32), runtime |
| aarch64 | `bl memchr` | `mov x2, #8192` | text inspection |
| riscv64 | `call memchr` | `li a2, 8192` | text inspection |

The idiom is mid-end, so the *match* is target-independent; what is per-target
is the declared `size_t` width, which is why the bound's width is compared with
`target_int_ir_type()` rather than hard-coded.  No cross-target runtime is
claimed: this host has no aarch64/riscv64 libc, and the cache carries only
`qemu-user`, no sysroot — stated plainly rather than implied by a compile.

### 9c.11.6 Escape hatches and the self-call hazard

`CCC_NO_MEMCHR_IDIOM=1`, `-fno-builtin-memchr`, `-fno-builtin`,
`-ffreestanding`, `-O0`/`-O1`, and a translation unit that implements `memchr`
itself all keep the scalar loop.  The last one needs the libcall to be
registered in three places (`Libcall` in `pass_policy`, `SYNTHESIZED` and
`reach()` in `builtin_policy`); missing any of them made a TU-defined `memchr`
the callee of its own loop — that was found by the corpus test, not by reading.

Known, documented behaviour change: for `n == 0` the original loop never forms
`p[i]`, while the call passes the pointer to libc.  Every libc `memchr` returns
immediately for `n == 0` without dereferencing, and Clang makes the same
substitution, so this is accepted — but it is written down here instead of being
discovered later.

### 9c.11.7 Kill switches are resolved per translation unit, not per function

Adding the new switch the obvious way (`LazyLock` read inside the pass) tripped
`tests/regression/check_env_test_hygiene.sh`, whose ratchet counts `env::var*`
sites in `src/passes/**` (budget 148 at the time, measured count 149).  The
budget's own rule is "lower it whenever a measurement comes in below it; never
raise it", so instead of raising it both `loop_idiom` switches were moved to
where the neighbouring passes already put theirs: `run_passes` (excluded from
the count) resolves `CCC_NO_LOOP_IDIOM` and `CCC_NO_MEMCHR_IDIOM` once and
installs a `LoopIdiomConfig` through `loop_idiom::set_config`.  That also
removes a real cost: `CCC_NO_LOOP_IDIOM` used to be read with `getenv` inside
`recognize_idioms`, i.e. **once per function**, so a 4000-function translation
unit paid 4000 `getenv` calls for a switch that cannot change mid-compile.  The
measured count is now 147 and the budget was tightened to it.

### 9c.11.8 Test inventory

| file | what it proves |
| --- | --- |
| `tests/regression/loop_idiom_memchr.c` | 256 needles x lengths 0..257 x every position, FNV checksum `3523653933815388291`, identical under GCC, Clang and both idiom settings |
| `tests/regression/loop_idiom_memchr_trunc.c` | the narrowing-index decline and the same-width control, stdout-identical to GCC and Clang |
| `tests/regression/i686_cmp_select_ptr.c` | Ptr select matrix on `-m32` (rr/ir/ri/memory shapes, all predicates) |
| `tests/corpus/test_loop_idiom_memchr.py` | matched shape, five near misses, every escape hatch, the `goto done` variant against GCC, all four targets, and the opt-level/`-mno-sse`/`-mavx2` sweep |
| `tests/corpus/test_i686_cmp_select_ptr.py` | the i386 ELF runs (fusion on and off), the `-m32` kernel including the 32-bit `size_t` argument, and the kill switch |
