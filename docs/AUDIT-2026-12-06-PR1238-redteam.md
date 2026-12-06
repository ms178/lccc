# Red-team audit: PR #1238 (AVX-512 / AVX2 intrinsics completion)

Date: 2026-12-06. Branch: `ms178-1/avx-intrinsics-audit` (origin/main
`c3c156266` + the PR's four commits + this session's fixes).
Target CPU in the brief: Intel Core i7-14700KF (Raptor Lake). Measurement
host for this audit: Intel Xeon @ 2.60 GHz, 2 vCPU, AVX-512 F/CD/BW/DQ/VL,
VBMI, VAES, GFNI. **Not the target CPU.** Hardware PMU counters were not
used in this audit; no performance claim is made here.

Reference compiler: GCC 16.2.0 (Debian Sid `gcc-16 16.2.0-8`, extracted to
`~/toolchains/gcc16/root`). It is the only oracle used in this session.
ICX, Clang/LLVM, mold, lld 23.1, and GAS 2.47 were not installed; none of
their results appear here.

## 0. Status

Branch `ms178-1/avx-intrinsics-audit` at commit `88d0091bc` (PR's four commits
+ the red-team commit). Local `ci_local.sh --fast` result: see section 8.

## 1. Verdict

PR #1238 must not be merged as-is. It adds 338 public intrinsic names, and
of the 261 names the oracle could execute, **117 produce results that differ
from GCC 16 at runtime** (45%). Another 24 names are accepted or rejected
differently from GCC. A further 46 added names are not defined by GCC 16 at
all. The PR's own regression tests did not compile on any compiler. The
PR's description (“header-syntax only verification”) is consistent with
this: nothing was executed against a reference.

This branch contains the fixes for the defects listed in section 3 that were
confirmed and validated in this session. It does **not** fix all 117 runtime
mismatches. Section 5 lists what remains.

## 2. Method

1. Inventory: the repo's own census (`scripts/audit_sse_avx_public_api.py`)
   and a definition-level count (`/home/user/audit/inventory.py`) against
   main and against the PR.
2. Differential oracle: `scripts/intrinsic_diff_oracle.py` (this branch).
   For each name it generates randomized inputs (fixed seed, 48 iterations,
   plus immediate variants), compiles one program with lccc and one with
   GCC 16 using the same flags, runs both natively, and compares an FNV hash
   of each result. It also records acceptance: whether each compiler accepts
   the intrinsic call at all.
3. Hand-checked control programs (`/home/user/audit/ctl/*.c`) for the
   defects that matter most. Each claim below cites one of them.
4. Regression tests: `tests/regression/pr1238_semantics_avx2_avx512.c`
   (independent scalar references; fails on the PR's headers with 116 checks
   failing, passes on the fixed headers under both GCC 16 and lccc).

## 3. Findings

Severity: **S1** wrong results or memory corruption in ordinary code;
**S2** rejects valid code or changes ABI; **S3** misplacement, dead code, or
misleading claim.

| ID | Sev | Finding | Evidence | Status |
|----|-----|---------|----------|--------|
| F1 | S1 | `__MM512_MASK_FROM_BITMASK` maps mask bit *i* to **qword** *i* (lanes 0..15 → 8 qwords) instead of dword *i*, and writes `__pm[8..15]` past the end of a 64-byte `__m512i`. Every masked add in the PR was wrong for `0xAAAA`: lanes 2,3,6,7… were selected. | `ctl/mask.c`: lccc `1000 9 1000 11`… vs GCC `1000 9 1000 11`… after fix; before fix lanes 2,3,6,7 were selected | **Fixed** (`__lccc_mask_dword`) |
| F2 | S1 | `_mm256_hadds_epi16`, `_mm256_hsub_epi16`, `_mm256_hsub_epi32`, `_mm256_hsubs_epi16`: result laid out as all x-pairs then all y-pairs across 16 lanes. Intel layout is per 128-bit lane: `[x-pairs(4), y-pairs(4)]` per lane. | `ctl/ctl.c`: lccc `3 203 7 207 …` vs GCC `3 7 11 15 203 …` | **Fixed** |
| F3 | S1 | `_mm256_shufflelo_epi16` / `_mm256_shufflehi_epi16` applied the immediate to lane 0 only. VPSHUFLW/HW applies it to both 128-bit lanes. | `ctl/ctl.c`: lccc changes only lane 0; GCC also reverses lane 1 | **Fixed** (macro over `_mm_shufflelo/hi_epi16` per half) |
| F4 | S1 | `_mm256_mul_epi32` used `__builtin_ia32_pmulld256` (VPMULLD, 32-bit low product). VPMULDQ is `_mm256_mul_epi32`. | oracle `_mm256_mul_epi32` mismatch; test `mul_epi32 (256)` | **Fixed** |
| F5 | S1 | `_mm512_mul_epi32` stored the low 32 bits of each even product and **zeroed the odd dwords**. The full signed 64-bit product must be the result. | `ctl/spot.c`: lccc `-21 0` vs GCC `-21 -1` | **Fixed** |
| F6 | S1 | `_mm512_unpacklo_ps` / `_mm512_unpackhi_ps` built the result from `a[0..7]`, `b[0..7]` without the per-128-bit-lane structure of VUNPCK*PS. | `ctl/spot.c`: lccc `0 100 1 101 2 102…` vs GCC `0 100 1 101 4 104…` | **Fixed** |
| F7 | S1 | `_mm512_sll_epi32` treated each lane of the `__m128i` count as a separate shift count. The instruction uses one count from the low 64 bits, and counts above 31 give zero. Lanes 4+ got garbage. | `ctl/spot.c`: lccc `4 4 4 4 1 1 1 1…` vs GCC `4 4 4 …` | **Fixed** |
| F8 | S1 | `_mm256_blend_epi16` built its mask with a 15-argument `_mm256_set_epi16` (wrong arity; mask order scrambled). | oracle divergence: "too few arguments to function '_mm256_set_epi16' (expected 16, have 15)" | **Fixed** (constant-index shuffle) |
| F9 | S2 | **Macro syntax errors.** The PR removed the `(__LCCC_IMMEDIATE(...), ` guard prefix from `_mm256_extract_epi8/16/32/64`, `_mm256_insert_epi8/16/32/64`, `_mm_permute_ps/pd`, and kept the closing `)`. Any program that uses these fails to compile. | compile error at `avx2_missing_intrinsics.c:154` on the PR head (checked against the PR's original headers): "expected expression before ')'" | **Fixed** (main's guarded forms restored for 13 macros) |
| F10 | S2 | `include/mmintrin.h` defined `__LCCC_IMMEDIATE(N,MAX,TEXT)` as **empty**, so every immediate range check (`_Static_assert`) disappears for every caller. GCC 16 and Clang refuse `_mm_extract_pi16(v, 4)`; the PR silently accepts it. | diff of `mmintrin.h` vs main | **Fixed** (file restored to main) |
| F11 | S2 | `_mm512_cmp{eq,ne,lt,le,nle,nlt}_{ps,pd}_mask` (and the `mask_` forms) call helper instructions `vcmpeqpd512` etc. that lccc does not define: "unknown SIMD helper instruction". Ordinary code using these intrinsics does not compile. | oracle: 24 acceptance divergences, listed in `oracle_pr1238_fixed2.json` | **Open** (section 5) |
| F12 | S2 | `_mm512_undefined_epi32/pd/ps` call `__builtin_ia32_undefined_*`, which lccc does not provide. | oracle: "implicit declaration of function '__builtin_ia32_undefined_si512'" | **Open** |
| F13 | S2 | `_mm512_dbsad_epu8`: type error in generated call ("unsigned int" vs `__m512i`). Generator or header issue, not yet bisected. | `oracle_pr1238.txt` | **Open** |
| F14 | S2 | `_mm256_cvt{,s,us}epi*_epi*` narrowing forms (e.g. `cvtepi64_epi32`, `cvtusepi32_epi8`) return `__m256i` where GCC returns `__m128i`; the 512-bit `cvtpd_epu*`/`cvtps_epi64` family is missing its helpers. | 25 mismatches listed in `oracle_pr1238_fixed2.json` | **Open** |
| F15 | S2 | `_mm_mask_shuffle_epi8`, `_mm_maskz_shuffle_epi8`, `_mm512_mask_storeu_epi16`, `_mm512_maskz_loadu_epi16`, `_mm512_reduce_add_ps`, `_mm512_broadcastsi128_si512`, and the FMA macros `_mm512_fmadd/fmsub/fnmadd…_ps/pd` (avx512fintrin.h:142 on main) are **removed** by the PR. Regressions unless re-added. | `git grep` on main vs PR | **Open** (section 5) |
| F16 | S3 | ISA placement: AVX-512 features are listed under AVX2 (`lzcnt_epi32/64`→CD; `max/min_epi64`, `max/min_epu64`→AVX512VL; `popcnt_*`→BITALG/VPOPCNTDQ; `sllv/srlv_epi16`→BW; `srav_epi16/64`, `sra_epi64`, `srai_epi64`, `abs_epi64`, `mullo_epi64`). The PR's "AVX2 149→234" claim is inflated. | `inventory.py`; ISA rules in `engineering/isa/` | **Open** |
| F17 | S3 | Churn with no stated purpose: `and/or/xor/andnot_si256` moved to generic operators; `_mm256_cvtep*` dereferences a `void*` return (aliasing); `emmintrin.h` and `wmmintrin.h` rewritten (`vpclmulqdq256`/`aes*256` replaced by per-lane 128-bit calls, which doubles the work). | diffs | **Open** |
| F18 | S3 | 46 added names match neither GCC 14 nor GCC 16 headers (e.g. `_mm256_and_epi32/64`, `_mm512_extract/insert_epi8/16/32/64`, `_mm512_setzero_si256`, `_mm512_set_epi64x`, `_mm512_round_ps/pd`, `_mm512_packss_epi16/32`, `_mm512_mul_epu32_builtin`, `_mm512_undefined_si512`). Public names that no reference defines are either fake or misnamed. | `/tmp/pr_added_notgcc.txt` (scratch; regenerate with the oracle inventory) | **Open** |
| F19 | S1 (perf) | **Backend gap:** a generic `__builtin_shufflevector` on `__m256i` with constant indices lowers to 16 scalar load/store pairs (`movswq`/`movw` sequences), where GCC emits one `vpblendw`/`vpshuflw`. The header fixes work around it for shuffle and blend only; the blend still spills the high-lane extracts through the stack (`vmovdqu` to `64(%rsp)`), so it is improved, not optimal. | `ctl/shf2.c` lccc vs GCC asm | **Open** (lowering work item) |
| F20 | S3 (perf/encoding) | With `-mavx2`, the 128-bit `_mm_shufflelo_epi16` lowers to a legacy-SSE `pshuflw` in one half and VEX `vpshuflw` in the other, mixing SSE and AVX encodings in one function. That can incur SSE/AVX transition penalties. | `ctl/shf3.c` asm | **Open** (encoding bug; not measured) |
| F21 | — | The PR's regression tests `avx2_missing_intrinsics.c` and `avx512f_missing_intrinsics.c` **do not compile on any compiler**: arity errors, undeclared identifiers, nonexistent intrinsic names (`_mm512_broadcastf32x4`, `_mm512_broadcastf64x2`), and a direct `#include <avx512fintrin.h>` that GCC rejects. The PR never ran them. | `/home/user/audit/pr1238-broken-tests/` | **Removed from the branch** (copies kept in the audit workspace) |
| F22 | S1 | **Generated header desync.** The PR hand-edited `include/lcccsimd.h` (scalar reductions dereference the `void *` result: `*(const unsigned int *)…`) and changed `scripts/gen_lcccsimd.py` (dropped outer parentheses from `__CCC_*_FROM_BUILTIN`) without regenerating. The committed header did not match the generator (`generated-simd-header-sync` FAIL: 133990 vs 134086 bytes), and the hand-edited reduction segfaults (`reduce_add_epu32/epi32` call on the PR header). Main's generator and header are consistent and correct on the same probe (`376 376 858993459376 858993459376`, checked by hand against the qword sum). | `ctl/red.c`, `ctl/red2.c`; gate log | **Fixed** (both files restored to main) |

Claims refuted by measurement:
- "The PR implements all missing AVX2 and AVX-512 intrinsics, verified":
  refuted (F1–F14). Many of the added bodies compute the wrong value.
- "Header-syntax only verification" is the PR's own admission and is
  accurate; no runtime check was made.
- "AVX2 entries 149 → 234": the count includes AVX-512 names (F16).

## 4. What this branch changes

- `include/avx512fintrin.h`: masked-add helper rewritten (F1); `mul_epi32`,
  `unpack{lo,hi}_ps`, `sll_epi32` rewritten (F5–F7). The `ps` unpack bodies
  use `__builtin_shufflevector`, with correct values for constant indices (`ctl/bi.c`). Generated-code quality was not checked; see F19.
- `include/avx2intrin.h`: `mul_epi32` (F4); `hadds`, `hsub` (16/32-bit),
  `hsubs` (F2); `shufflelo/hi` as macros (F3, F19 workaround); `blend_epi16`
  (F8); 6 immediate-checked macros restored (F9, F10).
- `include/avxintrin.h`: `_mm256_extract_epi16` and `_mm256_insert_epi16`
  parentheses (F9); `_mm_permute_ps/pd` guard restored (F9).
- `include/smmintrin.h`, `include/xmmintrin.h`: immediate-checked macros
  restored (F9).
- `include/mmintrin.h`: restored to main (F10).
- `include/lcccsimd.h`, `scripts/gen_lcccsimd.py`: restored to main (F22).
- `scripts/intrinsic_diff_oracle.py`: the differential oracle (new).
- `tests/regression/pr1238_semantics_avx2_avx512.{c,flags}`: the
  self-checking semantic test (new).
- Removed from the branch: the two PR regression tests (F21); copies in
  `/home/user/audit/pr1238-broken-tests/`.

## 5. Oracle results (`scripts/intrinsic_diff_oracle.py`, GCC 16 reference)

| Run | Names | Executed | Runtime mismatch | Acceptance divergence |
|-----|-------|----------|------------------|-----------------------|
| PR head (`oracle_pr1238.json`) | 292 | 261 | 130 | 25 |
| after F1–F10 + blend (`oracle_pr1238_fixed1.json`) | 292 | 261 | 117 | 25 |
| after blend/broadcast + F9 restore (`oracle_pr1238_fixed2.json`) | 292 | 262 | 117 | 24 |

The oracle numbers above were taken before the F22 revert. The revert affects only the reduction intrinsics, which the oracle does not run because they are outside the PR-added set in GCC 16 (F18).

Every mismatch is in a name that is **new in the PR** (main does not define
it; `classify` checked `_mm512_unpackhi_ps` and 129 others against
`/tmp/mainwt`). So the regressions are PR-introduced, not pre-existing.

The remaining 117 mismatches and 24 divergences are the open work. They are
listed by name in the JSON report. They are not hand-verified individually;
the claim is only that each is a runtime difference between lccc and GCC 16
on the oracle's inputs, reproducible with `scripts/intrinsic_diff_oracle.py
--names <name>`.

Note on harness false positives: cast intrinsics (e.g. `_mm512_castps128_ps512`)
leave the upper bits undefined, so an output hash can differ without a bug.
The oracle does not yet mask undefined lanes; cast names must be triaged by
hand before being called defects.

## 6. Open work (to do before this PR can be called correct)

1. F11, F12: add or remove the missing helpers (`vcmp*512`,
   `__builtin_ia32_undefined_*`). Compile-time failure is the most urgent item.
2. F14, F18: decide per name whether the 46 non-GCC names are removed or
   documented. Fix the narrowing `cvt` return types.
3. F15: restore the FMA macros and the masked store/load and reduction names,
   or justify their removal in the census.
4. F16: move AVX-512-only names out of the AVX2 census.
5. F17: revert the unjustified churn in `emmintrin.h`, `wmmintrin.h`,
   `avxintrin.h`.
6. The oracle must mask lanes that the Intel specification leaves undefined.
7. Native performance: no measurement is made in this audit. The
   shuffle lowering (F19) and the SSE/AVX encoding (F20) are the first two
   items for a codegen comparison against GCC 16 on the target CPU.
8. The remaining toolchains from the brief (ICX 2026, Clang/LLVM latest,
   mold, lld 23.1) are not installed and no results from them exist.

## 7. Reproduction

```
# oracle, six names (fast smoke):
python3 scripts/intrinsic_diff_oracle.py --names _mm256_hadds_epi16,_mm512_mul_epi32 --report /tmp/r.json
# semantic regression (must pass on lccc and GCC 16):
lccc -mavx2 -mavx512f -O2 tests/regression/pr1238_semantics_avx2_avx512.c && ./a.out
```

## 8. Gate results

Filled in from `/home/user/ci_fast.log` at the time of the commit. See the
follow-up document `docs/FOLLOWUP-2026-12-06-ms178-1.md` for the status of
each gate.

## 9. Second pass: alignr, blends, gates, and backend defects

Commit `d925383cb` corrects the VALIGN family and adds the two 512-bit blends.
The findings below were measured on this VM (Intel Xeon @ 2.60 GHz, no
hardware PMU; timings are `clock_gettime`, best of 5 runs, 1e8 iterations,
constant immediates). Nothing here is a claim about the i7-14700KF target.

### 9.1 Fixed and validated

| ID | Sev | Finding | Evidence | Status |
|----|-----|---------|----------|--------|
| F22 | S1 | `_mm512_alignr_epi32/64` and `_mm256_alignr_epi32/64` used `b[i-n]` and per-128-bit-lane mixing. VALIGND/VALIGNQ are `result[i] = (i+n < N) ? b[i+n] : a[i+n-N]`, `n = imm mod N`. Oracle had them mismatching at imm 0 and 1. | `tests/regression/pr1238_align_blend.c` (1024 constant immediates over four forms, plus blend masks), GCC 16.2 passes; pre-fix headers fail to compile the test (mutation). | **Fixed** (`d925383cb`) |
| F23 | S2 | `_mm512_mask_blend_epi32/64` absent from lccc (GCC 16 defines them). | census `avx512fintrin.h` missing 1119 -> 1117. | **Fixed** (`d925383cb`) |
| F24 | S3 | Census record and engineering inventory were stale. | Re-recorded: 5590 -> 5588 missing, gain-direction only; inventory adds 2 names and the alignr wrapper dependencies. | **Fixed** (`d925383cb`) |

Implementation: the select mask is the sign bit of `(N-1-pos)`, widened to
all-ones, so no k-mask goes through memory. The lane index table is a
`static const` loaded with one unaligned load. Two permutes and an
and/andnot/or select replace the old per-lane code.

### 9.2 Gate results on the current tree

| Gate | Result | Cause and action |
|------|--------|------------------|
| trapv-boundary-matrix-m32, mmx-intrinsics | PASS | `-lgcc` on `-m32` needed `lib32gcc-14-dev` (lccc searches the host GCC 14 directory). Environment fix, no code change. |
| asm-operand-diagnostics | PASS | The earlier failure predates the probe fix in the repository (`-fno-pic` oracle, already in place). Re-run with the gate's own environment: rc 0. |
| x86-asm-register-operands | PASS | Earlier failure predates commit `53e16976e` (GCC run under `LC_ALL=C`). Re-run: 18 shapes, 19 diagnostics, 600 statements equal to GCC. |
| char-literal-encoding | PASS after harness fix (uncommitted at this writing) | GCC printed curly quotes in two `subprocess` calls that compare diagnostic words. Both now run under `LC_ALL=C`, the policy the asm gate already uses. Result: 1208 cases, 0 differ (was 195 FAIL lines). |
| generated-x86-arch-table-sync | FAIL (open) | Two separate causes, see 9.3 items D7. The `-march=` rule check is corrected in `scripts/gen_x86_arch_table.py`; table drift vs GCC 16.2.0-8 remains and regeneration was rejected. |
| intrinsic-feature-gate | PASS | Targeted run. |

### 9.3 Open defects (measured)

D1. **lccc -O2 miscompile in a large function.** `known-bugs/align_switch_128.c`
    (outside the gate's glob). A 128-case switch of
    `_mm512_alignr_epi64(a, b, i)` returns a stale word for a contiguous run
    of immediates. Current headers: imm 51..69 return
    `4683770281062760458` in lane 0, `bad=19`. Previous headers: imm 81 zeros,
    `bad=1`. GCC 16.2 is correct; lccc `-O0`/`-O1` were correct for the previous header (not re-measured for the current one). Splitting into
    32-case or per-immediate functions removes it. The reproducer is the
    evidence; the trigger is function size and code shape. This is the
    highest-risk item: it is a silent wrong-result bug at `-O2`.

D2. **Constant vectors are rebuilt through stack temporaries every iteration.**
    In the benchmark loop, `_mm512_set_epi64(7..0)`, each `_mm512_set1_*`
    constant, and each mask are stored with scalar moves, then reloaded through
    an `lea; and $-64` aligned temporary. The 128-case reproducer switch has an 88 KB frame.
    Constants are not hoisted and are not placed in `.rodata`. This is the
    same class as the earlier 512-bit constant `__builtin_shufflevector`
    defect (344-byte frame).

D3. **Performance gap, measured.** `valignq512`: GCC 16.2 1.03 ns/iter; lccc
    before this change 41-44 ns; lccc now 11-12 ns. `valignd256`: GCC 0.96 ns;
    lccc before 14 ns; lccc now 12 ns. The remaining gap is D2, not the
    instruction count. A native `valign` primitive would remove the permute
    pair, but lccc has no IR path for `valignd/q` (the encoder knows
    `valignd`). Vector-blend `vpblendm*`, and `vpmovm2*`, are also absent
    from the IR path.

D4. **Missing SSE4.2 string-compare family.** `_mm_cmpestri`, `_mm_cmpestrm`,
    `_mm_cmpestra/c/s/z` and `_mm_cmpistri/m/a/c/s/z`: 12 intrinsics, all
    absent from lccc, all present in GCC 16. With `-msse4.2`, lccc reports an
    implicit declaration and a semantic-analysis error. This is a missing
    family, not an implicit-declaration bug. The encoder knows `vpcmpest*`;
    the IR and builtin path does not exist.

D5. **`vpermi2d512` is mapped to a single-source permute.**
    `src/ir/lowering/expr_builtins_lcccsimd.rs` maps `vpermi2d512` to
    `PermutexvarEp32`, which ignores the second source. No header calls it
    today, so the bug is latent: a direct use returns the wrong result.
    `_mm512_permutex2var_*` is absent from lccc.

D6. **`-march=athlon-4` tune macros.** lccc's `-m32 -march=athlon-4` macro set
    is identical to GCC 16's (four macros, including `__tune_athlon_sse__`).
    The generator's rule check was wrong: it took the `-march=` tunes from a
    `-mtune=` measurement, which under the default ISA omits the SSE
    companion. The check now uses the `-march=` measurement; that part passes
    for all CPU names.

D7. **`arch_table.rs` drifted from GCC 16.2.0-8, and regeneration is
    unsafe.** `--check` reports drift in `amdfam10`, `arrowlake`,
    `arrowlake-s` (diff not reviewed in full) and `general-regs-only`
    (adds `Aes, Pclmul, Sha`). Regeneration was run and reverted: it removes
    `__tune_athlon_sse__` from every athlon `-march=` row, which would make
    `-march=athlon-4` diverge from GCC. Root cause: a row carries one tune list
    but `-march=` and `-mtune=` need different ones. A schema change is needed
    before regeneration. The drift in `general-regs-only` is unexplained and
    needs its own review.

D8. **`"i"(sym)` acceptance under PIE/PIC.** lccc accepts an undefined symbol
    and a default-visibility global as an `"i"` operand where GCC 16 rejects
    them (`impossible constraint in 'asm'`). Under `-fPIE`, lccc's link then
    fails with `R_X86_64_32S ... PIE`. Static and hidden symbols are accepted
    by both. Location: `immediate_satisfiable` in
    `src/frontend/parser/asm_validate.rs`. Needs linkage and PIC knowledge.
    The gate's folding probe passes and does not cover this case.

D9. **Mask expansion through scalar moves.** `__lccc_mask_dword` and
    `__lccc_mask_qword` build the lane vector from eight scalar shift-negate
    values in a compound literal, which goes through the stack. This is the
    k-mask cost behind the masked intrinsics, and it is slower than a single
    `vpblendm*`/`vpmovm2*` once those exist.

D10. **Latent: `_mm512_undefined_*`, `_mm512_reduce_add_epu*`, `_mm512_setr_ps`.**
    Still open from section 3 (F12, and the reduction and setr items).

### 9.4 Next steps (ordered by risk)

1. D1: fix the backend miscompile or prove it absent with a smaller reproducer;
   until then the alignr test stays function-split and the reproducer stays
   under `known-bugs/`.
2. D2: hoist and pool constant vectors into `.rodata` (one load instead of a
   stack round trip). Expected to close most of the D3 gap; measure again.
3. D4: implement the SSE4.2 string-compare family (native if possible, with a
   GCC-16 oracle test over every immediate).
4. D5: remap or reject `vpermi2d512`; add a two-source permute path.
5. D7: separate `-march=` and `-mtune=` tune lists in the table schema, then
   review the drift line by line before regenerating.
6. D8: sema or back-end fix for PIC-aware `"i"` acceptance, with a PIE link test.
7. D3/D9: add native `valignd/q`, `vpblendm*`, `vpmovm2*` primitives; then remove
   the vector-select workaround where it is slower.
