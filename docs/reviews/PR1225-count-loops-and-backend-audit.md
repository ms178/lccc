# PR #1225: count/loop optimizations and backend correctness audit

Date: 2026-12-03. Base: `932426c0a91af9e4d49880c1267db6b98c12e529`.
Code audit and local validation include `9c58f7c`. This is a self-audit, not
an independent engineering approval or a proof that every input is correct.
The current-head hosted result is authoritative on
[PR #1225](https://github.com/ms178/lccc/pull/1225/checks).

## Scope and decisions

The review covered every production-code change in the patch, the new gates,
their CI/local registration, and their measurement assumptions:

| Area | Safety boundary / design decision |
| --- | --- |
| Count facts and predicate lowering | Count bounds use the operation's width, not an accidentally narrower producer. Round-trip cast elimination requires known-bit evidence. Preserve explicit scalar POPCNT, shared producers, and the distinction between total and nonzero-only scans. |
| Split CLZ/CTZ composition | The zero test must inspect the entire scanned half. Both halves must derive from the same full-width value. Addition and OR have different zero-input behavior; non-total forms require nonzero evidence. Refuse a 64-bit scan on ILP32. |
| BZHI formation | Distinguish a low-bits mask from `~(1 << n)`. Respect the hardware low-byte index and narrower mask widths; sign-extended 32-bit shifts need a stricter range proof. |
| Closed-form loops | Only innermost one-/two-block affine loops with a preheader, constant trip evidence, and no memory, calls, volatile access, or assembly. Ordered predicates must exit before wrapping. Equality exits use the least reachable modular distance, not an unbounded simulation. Preserve live-out casts and phi edges. |
| Packed switch LUTs | Split an ILP32 64-bit table into dwords; explicitly mask the half-index before shifting. Keep the independent out-of-range/default selection. |
| i686 pair-width propagation | A narrow proof must cover **all** definitions, including copy webs and constant/untyped alternatives. A bidirectional worklist replaces the old 100-round wide-propagation cap. |
| i686 pair staging | Loader and staging code share the one-GPR admissibility predicate. Preserve an ECX-homed lhs and EDX-homed count before using those registers as scratch, including proven-zero-extended wide values. |
| i686 selects / sign flags | Guard aliases, full-width scratch overwrites, partial registers, implicit operands, and CFG successors. Sign-only rewrites may not expose arithmetic CF/OF to later consumers. Do not turn a self-clearing XOR/SUB into a read-modify-write copy propagation. |
| x86-64 return homes | Retarget defined count and three-address roots only. A q-form count fits in 32 bits without changing its source width; an arbitrary q-form BMI result does not. Keep BSF/BSR out because their zero-source destination is undefined. |
| AArch64 vector addressing | Access-width-scaled unsigned offsets use LDR/STR; signed unscaled offsets use LDUR/STUR. Register offsets and staged large offsets remain distinct. Tests assemble the emitted instructions, not just match text. |
| Shared x86 operand decoding | Count top-level operand separators, not commas inside SIB addresses. Single-operand IMUL has an implicit accumulator pair even with an indexed memory operand. |
| Harnesses / CI | Exact new semantic-oracle pins, checksum agreement before timing, explicit ablation, warning rejection, negative controls, mandatory requested cross execution, and direct CI/local gate registration. |

RISC-V has no target-specific edit in this patch; it exercises the target-neutral
count, loop, and LUT decisions through the cross-execution gates. QEMU results
are correctness results, not target-hardware performance measurements.

## Confirmed red-team findings and root fixes

1. **Split-scan predicate width.** A test of only a byte could select the wrong
   half for values such as `0x0100`. The fold now requires matching half widths.
2. **Producer/copy-web width.** A stale wide use context could mark a boolean as
   a pair; a source-only narrow proof could then lose the high half of a mixed
   phi. Eight focused width tests include a 641-value cyclic web and reversed
   edge order. The old five-pass/three-fail result became eight passes.
3. **Partial-register liveness and scratch selection.** Byte/word writes were
   treated as killing their whole parent. The initial regressions were one
   pass/two failures. Requiring a full overwrite fixed scratch selection, but a
   whole-family merge-read alone blocked two valid narrow-compare folds. Four
   byte lanes per GPR preserve both safety and those optimizations. Coverage
   includes upper-byte aliases, full-width address reads, successor joins,
   256 family-mask round trips, and 196,608 independent lane-projection checks.
4. **Indexed IMUL.** `imull (%esi,%edi,4), %ecx` incorrectly reported reads
   `0x00c0`, not `0x00c2`: its old ECX multiplicand was missing. Raw comma
   counting also hid implicit EAX/EDX traffic for one-operand indexed IMUL in
   both x86 backends. The shared top-level-comma parser fixes the cause. Tests
   distinguish all operand arities, indexed/index-only addresses, and widths.
   The i686 implicit table also now includes CPUID's ECX subleaf, XLAT's AL
   index, and INS's destination pointer. The old CPUID test asserted the
   incomplete read set; it now asserts both architectural inputs.
5. **Fresh SSA-ID exhaustion.** Closed-form materialization used saturating
   allocation and could reuse the final ID. A failing refusal test demonstrated
   the problem. The pass checks a sufficient ID budget before any mutation,
   using the sound scan rather than trusting a stale watermark. Both loop
   shapes test exhaustion, stale metadata, and a near-limit successful control.
6. **Zero-extended pair staging.** The loader accepted a one-GPR home for a
   proven-zero-extended wide value, but the shift/rotate staging predicate did
   not. A failing case overwrote an ECX-homed lhs with the EBX-homed count. The
   shared predicate and RHS-home guard fix the discrepancy. A small instruction
   interpreter checks all 49 lhs/count GPR-home pairs and four narrow/wide
   combinations: **196 cases**, including home aliasing.

A subsequent hosted run exposed a standalone-probe integration defect: its
extracted x86 classifier did not include the shared parser's module. The probe
now extracts the actual `last_top_level_comma` implementation under its real
module path. Its independently reviewed fixture grew from 23 to 50 cases,
covering indexed IMUL arities and widths; all 50 pass with warnings denied.
The production decoder fix was not reverted, copied into a separate substitute,
or exempted from CI.

No assertion was disabled to obtain the passing results. Conservative refusals
remain for unproved cases; instruction-count and ablation controls still require
the intended positive optimizations.

## Targeted local validation

Only targeted validation was run locally, not the full local CI suite. Builds
use `fastbuild`, one Cargo job, and an explicitly configured **4 GiB swap file**.
The newest standalone compiler includes the final pair-staging correction.

| Check | Observed result |
| --- | --- |
| Assertion-enabled i686 peepholes | 478 passed, 0 failed, 1 pre-existing ignored |
| x86-64 peephole type/operand oracles | 50 passed |
| x86-64 return-home tests | 43 passed |
| i686 pair/carrier tests | 11 passed, including the 196-case staging matrix |
| Closed-form loop tests | 11 passed; exhaustive 256³ equality-exit cases, ordered-exit checks, full-u64 orbit, effects/refusals, metadata and ID limits |
| Bit-idiom tests | 351 passed |
| Pair-width / vector-address / switch-LUT tests | 8 / 5 / 14 passed |
| Additional implicit-operand filtered tests | 82 passed (overlap with the above; not an additive total) |
| Strict Clippy policy | PASS; 75 lint names, 0 unknown names, no warnings |
| Carry differential fuzz | Seeds 9–16: 80 functions plus the fixed fixture, 15 configurations each, negative control passed |
| Affine-loop runtime gate | 36 modes across x86-64, i686, AArch64, RV64; six harness rejection tests passed |
| Selected LUT/sign/FP cross execution | 36 contracts across AArch64/RV64 passed |
| Count observations | PASS; checksum/effects `245f21e2c05c4eb8 139776` |
| Benchmark-harness offline tests | 4 passed; stale/missing versions, invalid budgets, inherited ablation, vendor disagreement, and sample retention |
| CI lane plan / partition / parity | PASS; 658 commands, 61 registered invocation contracts |
| Format, diff whitespace, environment hygiene | PASS; 146 pass-pipeline environment reads, budget 150 |

Fresh debugging with the `9c58f7c` compiler and verification-enabled long-trip
fixture completed normally in native and m32 GDB. Both returned
`301ead8bb30bfe18 2600 2600`. Native Memcheck reported zero errors and zero
leaks. An earlier m32 Valgrind invocation failed during loader redirection
before entering the program; it is **not** a passing m32 Memcheck result.
No objtool/pahole result is claimed.

Local Clang 23.1.6 and ICX installation were unavailable. Local cross startup
assembly used cached Clang 23.1.5, explicitly **not** a substitute semantic
oracle. The exact three-vendor comparisons below ran successfully on the
hosted authenticated ICX lane. Unrelated historical 23.1.5 gates remain pinned
to their own existing contracts.

## Measured results, with attribution limits

### Exact-vendor hosted evidence

[Successful job 144581713182](https://github.com/ms178/lccc/actions/runs/47196878204/job/144581713182)
ran at `8a357ed98b96cd41987c6cfa3679149952963277`. All 28 non-skipped checks on
that commit succeeded; three were skipped. These historical results do not
replace checking the final PR head after the later audit corrections.
The retained [machine-readable evidence](../performance/pr1225/hosted-oracles.json)
identifies:

- GCC **16.2.0**;
- Clang **23.1.6**, LLVM commit `5b10d2d74929eae78912771222c9855af97496f4`;
- authenticated Intel ICX **2026.2.1**, build `2026.2.1.20261118`.

The affine gate passed **40 runtime modes** over four targets. All three vendors
matched LCCC's enabled x86-64 O2 instruction counts:

| Function group | LCCC on | LCCC loop pass off | Each requested vendor |
| --- | ---: | ---: | ---: |
| wrap up/down, signed crossing, long odd/even | 2 | 7 | 2 |
| long 64-bit trip count | 3 | 7 | 3 |
| full u64 orbit | 2 | 6 | 2 |

The count gate covered **51 native forms**, eight LCCC modes, and agreeing
vendor runtime/effect checks. Representative instruction counts:

| Function | LCCC on | bit_idioms off | GCC | Clang | ICX |
| --- | ---: | ---: | ---: | ---: | ---: |
| `co_cap64` | 2 | 27 | 2 | 2 | 2 |
| `co_inverse64` | 2 | 28 | 2 | 2 | 2 |
| `co_div64` | 11 | 32 | 13 | 8 | 8 |
| `co_nonzero64` | 6 | 27 | 10 | 6 | 6 |

Those are **instruction counts**, not cycle counts or timing predictions.
In particular, LCCC does not match Clang/ICX on every form.

### Generated-program timing

Same hosted Xeon Platinum 8573C runner; separate translation units, no LTO,
two warmups and nine alternating-order samples per compiler, 268,435,456 loop
iterations per sample. Checksums must agree before any timings are reported.
The driver is compiled by each tested compiler, so loop/call overhead is part
of the result. No CPU pinning, PMU measurement, confidence interval, or
application-wide claim is made. All samples exceeded the harness's 0.2 s
short-sample warning threshold.

| Synthetic case | LCCC median s | Same binary, bit_idioms off | GCC s | Clang s | ICX s | Off/on ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| bounded popcount | 0.5940 | 0.9097 | 0.5382 | 0.5437 | 0.5440 | 1.531× |
| zero preimage | 0.6126 | 0.9073 | 0.5786 | 0.6180 | 0.6176 | 1.481× |
| nonzero implication | 0.6972 | 0.9127 | 0.6291 | 0.6556 | 0.6555 | 1.309× |

This is a **same-binary pass ablation**, not a saved-pre-PR baseline and not
proof of a general application speedup. GCC is faster than LCCC in all three
rows on this runner. Full timing samples are retained by the hosted job's
`intel-evidence/count-timings.json` artifact; the checked-in receipt contains
the API-accessible medians, versions, checksums, host, and scope.

### Compiler-latency refinement

The byte-liveness correctness repair initially added work to common MOV rows.
A conservative whole-family-only design was rejected because it blocked two
existing folds. The retained exact-lane design was then improved by deferring
the general decoder until needed and replacing eight per-register conversion
branches with constant-work bit spreading/compaction.

A separate local experiment compiled `carry_chain_adders.c` at O2 with three
fastbuild binaries, one pinned CPU, two warmups, and nine alternating-order
samples. [Raw samples and binary/source hashes](../performance/pr1225/compiler-latency.json):

| Target | Before correctness fix | Eager exact lanes | Lazy/compact exact lanes |
| --- | ---: | ---: | ---: |
| i686 | 0.8585 s | 0.9128 s | 0.8557 s |
| x86-64 | 1.2772 s | 1.2634 s | 1.2818 s |

The i686 median fell about **6.3%** versus the eager implementation and returned
near the pre-fix level. Eager and lazy implementations emitted byte-identical
assembly on both targets. This measures development-profile compiler latency
on one source, not generated runtime or release-build throughput. The x86-64
spread is not presented as a speed improvement.

## Reproduction and review artifacts

Build and assertion-test settings:

```sh
LCCC_SWAP_SIZE=4G LCCC_BUILD_JOBS=1 CARGO_BUILD_JOBS=1 bash scripts/build_lccc_fast.sh
RUSTFLAGS="$(cat target/lccc-rustflags)" cargo test --profile fastbuild --lib --locked -j 1 \
  --config 'target.x86_64-unknown-linux-gnu.linker="clang"' \
  --config 'profile.fastbuild.debug-assertions=true' \
  -- backend::i686::codegen::peephole:: --test-threads=2
python3 scripts/check_clippy_policy.py
```

Use the corresponding targeted filters above, rather than launching full local
CI. Runtime and exact-oracle entry points are
`check_carry_chain_fuzz.py`, `check_loop_closed_form.py`,
`check_count_observations.py`, and `scripts/benchmark_count_observations.py`.
For the last two exact-vendor comparisons, pass GCC 16.2, the isolated verified
Clang 23.1.6 binary, and `LCCC_ICX_BIN` from the authenticated provisioner.
The workflow records receipts and fails on a version mismatch; it does not
silently use the runner's default compiler.

`ms178-1.patch` is the complete base-to-head review snapshot, refreshed after
validated pushes and kept outside the tracked source diff. The small JSON
receipts in `docs/performance/pr1225/` preserve review evidence; binaries,
build trees, and bulk logs are not committed.
