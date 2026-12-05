# Bounded scans and GNU stack-allocation semantics

This continues MB-44 / GP-18 after merged PR #1232. It does not count existing
builtin names, the earlier early-exit unroller, or the merged 50 library rules
as new implementations. Dynamic/large scans, general formatting and native
non-x86 profitability remain open.

## Remove an exit-merge cost, not a bounds check

The existing early-exit unroller can reduce loop-control work but funnel each
mismatch through a shared return. That creates live-out phis and register
pressure on the short-match path. This change specializes a small terminal
integer refinement for each guarded iteration, resolving those phis per edge
and giving every copy fresh SSA definitions. It never moves the loads or the
nonzero bit-scan refinement above the mismatch guard.

The new O2 policy is x86-64-only, capped at two iterations and conditional on
compact-return eligibility. O3 retains the existing factor-eight opportunity;
size optimization remains rolled. These are bounded policies, not claims that
the same factor is optimal on every CPU.

Eligibility retains the original exact-trip, overflow and divisibility proofs.
The body must be read-only and clone-safe, with no calls, stores, atomics or
volatile loads. A compact exit must be exclusive and terminal, return a scalar
integer, contain at most six cheap scalar instructions, and add no more than
24 instructions. Memory operations, division/multiplication, FP/vector work,
address-taken labels and asm-goto references exclude compact specialization.
General successor/exception-region duplication is outside this transformation.

The independent controls are:

- `CCC_DISABLE_PASSES=early_exit_unroll`: retain the rolled scan.
- `CCC_DISABLE_PASSES=early_exit_return`: retain the shared exit after unrolling.
- `CCC_EARLY_EXIT_UNROLL_FACTOR=1|2|4|8`: price an explicit budget without
  bypassing trip-count, memory-safety or scalar code-growth requirements.

The census records exactly one new knob for this bounded measurement control;
no function-size, panic, unsafe or undocumented-knob threshold is raised. The
alloca lowering is a separate helper rather than growing the builtin dispatcher
past its existing function-size budget.

`check_zlib_compare256.py` compares unchanged kernel values, every mismatch and
alignment, protected-page tails, and seven held-out byte/word/reverse/dynamic/
volatile/write shapes. Separate return-value and speculative-load mutations
must fail. The codegen control requires two guarded refinements without
callee-saved pushes in the canonical O2 kernel; its disabled and size controls
retain one word comparison. Explicit 1/2/4/8-way controls keep their exact
comparison counts and protected-page behavior; invalid factors fall back to
the default, and neither size mode nor pass-disable controls can be bypassed.
The pointer-IV gate checks its original single-counter shape with unrolling
isolated, then separately proves paired indices in the default unrolled code.
Cross execution checks values, not speed.

Cloned steps now retain instruction-parallel source spans and inline-instance
IDs from both the latch and header. Synthesized phi copies receive unknown
provenance rather than a fabricated line, and the final instruction-for-
instruction latch retains its original records. Factors 2/4/8, partially
tracked blocks and compact returns are explicit metadata-verifier controls.

`measure_bounded_scan.py` uses one GCC-built driver object for all arms,
randomized paired rounds on one pinned CPU, exact checksums and guarded loads
before timing, and early/late/equal/mixed distributions. It records compiler
hashes, object sizes, controls and all samples in scratch or hosted artifacts.
An error retains an explicitly incomplete record and cannot earn a timing
verdict. Whole-program gzip/LZ4/Huffman comparisons are separate from this
kernel: neither static instruction counts nor a kernel win establish a
compression-throughput win.

## Why the generic O2 budget is two copies

The [same-host experiment](https://github.com/ms178/lccc/actions/runs/47527340099)
used candidate `eb28212`, main `532437d`, GCC 16.2.0, Clang 23.1.7 and Intel's
PPA ICX 2026.2.1. All arms passed values and guard pages before 11 randomized
paired timing rounds on one pinned AMD EPYC 9V45 CPU. These are measured
median nanoseconds per call, not a significance claim or an application win:

| Profile / arm | Early | Late | Equal | Mixed | Symbol bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Portable main | 1.262 | 8.479 | 6.730 | 6.261 | 55 |
| Portable two copies | 1.269 | 6.545 | 5.501 | 4.154 | 89 |
| Portable four copies | 1.280 | 7.996 | 7.780 | 3.904 | 158 |
| Portable GCC | 1.369 | 7.489 | 8.461 | 5.913 | 81 |
| Portable Clang | 1.380 | 5.529 | 5.715 | 4.020 | 121 |
| Portable ICX | 1.268 | 7.788 | 8.008 | 5.325 | 79 |
| Native main | 1.240 | 8.357 | 6.758 | 6.454 | 56 |
| Native two copies | 1.246 | 6.937 | 5.601 | 4.203 | 93 |
| Native four copies | 1.253 | 8.079 | 7.807 | 3.922 | 166 |
| Native GCC | 1.338 | 7.519 | 8.797 | 6.046 | 86 |
| Native Clang | 1.339 | 5.310 | 5.420 | 3.698 | 399 |
| Native ICX | 1.236 | 7.878 | 8.144 | 5.232 | 79 |

Four copies won more mixed matches but regressed equal scans by about 16% in
the portable experiment. Two copies traded about 6% of that mixed-match gain
for a smaller body and better late/equal behavior. The earlier Intel Xeon
experiment favored four copies, but two still improved its late/equal/mixed
medians over the rolled control. A generic target cannot assume either CPU,
so two is the conservative default; eight remains an O3 opportunity, not an
assertion that more copies always help. The final default must be remeasured
at its own head, not represented as the source of this earlier experiment.

The whole-program Huffman/LZ4/gzip executables in that hosted experiment were
byte-identical to main; their timing fluctuations do not establish a speedup.
ICX objects use the vendor link driver for their required Intel runtime, while
all scan arms retain the same GCC-built timing and guard helper objects.

A later Intel Xeon address-cost screen compared the current body, main, GCC,
Clang, displacement addressing and an exit-only index in 11 paired rounds.
Every arm passed exhaustive values and protected tails. Displacement changes
were within the measured noise; the exit-only index regressed late/equal
paired medians by 11.2%/4.6%. Neither alternative was integrated. Narrow
unsigned indices still require a no-wrap proof before pointer-width address
rewrites; a shorter assembly sequence is not evidence that the rewrite is
legal or profitable.

## Keep alloca checking and lowering in the same context

The aligned stack-allocation spellings already existed, but their argument
handling accepted invalid calls and silently substituted an alignment when
an expression was not a literal. The new contract checks arity and formal
`size_t` conversions before validating alignment/max immediates, including
explicit reserved-name prototypes. Alignment is a power of two in the GCC
range of 8 through 2^31 bits. The maximum is diagnostic metadata, never an
allocation cap, runtime branch or evaluated expression.

Only the size is lowered as runtime work, exactly once, using a value
conversion rather than interpreting floating-point bits as an integer. The
backend's dynamic-allocation machinery is unchanged. Local object/nested
function shadows and declared bare `alloca` retain ordinary binding; this does
not introduce a new exception for user definitions with reserved names.

Complex immediates use a conversion-specific real/imaginary projection, not a
fake scalar `IrConst` for the complex expression. Component casts round in
their actual format. Finite products and quotients use exact dyadic integers
and rational division, sharing the decimal parser's one-rounding primitive;
this preserves cancellation and avoids overflowing an intermediate squared
denominator. A small component cache stores successes and refusals so nested
products cannot cause exponential work. The regression's independent Python
`Fraction` oracle amplifies one-ulp errors into invalid alignments. Non-finite
arithmetic, zero division and unproved discarded computations stay refused.
Both result components must pass the whole-operation proof, even when only
one will be projected. Exact subnormal values are allowed; an additional
precision-losing subnormal conversion is not, matching GNU's folding boundary.
This is not a general complex constant-expression implementation.

The same review found a runtime size bug hidden by simple function-return
witnesses: direct complex arithmetic produced a pair's address, which the
alloca path treated as a numeric size. It now evaluates the expression once,
loads its real component and then converts to `size_t`. GNU complex
construction also now has an argument-dependent semantic type and uses the
shared target layout/stores, including 24-byte i686 and 32-byte 64-bit complex
long double. Invalid component types/arity produce diagnostics rather than
an unchecked fallback. Wide low bits, signed zero, NaN/infinity separation,
effects, computed sizes and static type/layout queries have independent
controls. The freestanding AArch64/RISC-V witnesses use the small, pinned
[compiler-rt test runtime](../../tests/regression/fixtures/compiler_rt_quad/README.md)
built by the exact Clang oracle; they do not skip long-double conversions
because the sandbox lacks a target libc. Those runs establish correctness,
not native non-x86 profitability or nondefault floating-environment behavior.

The alignment verdict is carried from sema to lowering. This matters at O0:
`__builtin_constant_p(const_object)` can select a different arm in an immediate
context than in the general initializer cache. Re-evaluating an accepted
alignment once produced an unresolved call to `__builtin_alloca_with_align`.
The sparse verdict map uses source spans so initializer canonicalization can
clone expressions without losing the decision. An invalid lowering-only
immediate emits a diagnostic rather than falling through to a library call.
At optimized levels an unresolved `__builtin_constant_p(n)` stays unresolved:
`constant_p(n) ? n : 512` cannot justify a fixed alignment. Equal-arm and
integer-times-zero identities may still prove a value without answering the
query. They compare converted constants bitwise (including signed zero) and
never discard volatile/atomic reads or side-effecting conditions. In contrast,
`__builtin_choose_expr` resolves its selector immediately, even at O2.
Source diagnostics use a separate proof mode: a value-only identity must not
silence `-Wint-in-bool-context` for `n * 0` or `n ? 3 : 3`. Constant selected
arms also retain the warning when another arm has nonconstant source form.
Conversion and shift-count diagnostics still need the proved value, not the
source-operator restriction. A nested `__builtin_constant_p(n * 0)` likewise
uses a value proof for its unevaluated argument and returns one. Unproven
queries resolve to zero at O0; optimized queries remain deferred unless
volatile/atomic access or an effectful call proves the negative answer.
GNU pure/const call metadata is kept with the resolved entity, not a basename
that could refer to a shadowing local function or function-pointer object.
The warning and `-Werror` controls run at O0/O2 across all four targets.

Ordinary const objects are query inputs only in optimized function scope.
They must not acquire a positive answer from an ordinary initializer-value
cache at O0 or file scope. A sparse argument-span map carries resolved query
verdicts through initializer cloning into lowering, just as the alignment map
carries the alloca verdict. The independent runtime expectation covers file,
automatic and local-static storage, eager choose-expression selectors and
unevaluated effects; wrong file-scope and O0-local values are mutation controls.
A global declaration is evidence only when it is the query operand's actual
binding: a shadowing parameter/local must remain available to later inlining
and propagation, not inherit the hidden global's negative answer.
The same review restores signed constant-arithmetic overflow diagnostics and
the fixed unsigned argument conversions of traditional bit builtins. A
constant invalid shift retains its shift warning without gaining a spurious
Boolean-operator warning; this source-form test never relaxes the ICE check.
The review also caught 128-bit truncation in conditional constant conversion;
sema and lowering now share a full-width integer conversion. The controls cover
wide upper bits, GNU omitted-middle conditionals, signed zero and observable
conditions, not just alignment values. A local function-pointer or nested
function named `__builtin_constant_p` remains an effectful ordinary call; a
linked prototype alone retains the builtin interface.

The GNU runtime conditional had a separate width bug: it compared the already
lowered condition at machine-word width. It now reuses the ordinary typed
Boolean conversion without re-evaluating the condition. High integer limbs,
floating signed zero, subnormals and NaNs keep their scalar truth semantics;
a complex else arm cannot make a scalar condition an address of a complex
object. The freestanding `conditional_gnu_truth.c` witness checks these paths,
arm conversions, and exactly-once/short-circuit effects on all four targets.

The regression matrix includes syntax-only/assembly diagnostics, all five
optimization modes, native/m32/freestanding bindings, four-target execution,
zero through 257-byte requests, independent live allocations, sentinels,
mode-sensitive constant queries and a corrupted-byte mutation. GCC 16.2 is the
oracle for floating immediates and the max-hint spelling; Clang 23.1.7 checks
the shared subset rather than pretending to implement those GCC extensions.

The binding fixture also exposed a warning defect: an unsigned byte/short or
narrow unsigned bit-field promotes to signed `int` without acquiring negative
values. `-Wsign-compare` now recognizes that range. Signed narrow operands and
potentially negative arithmetic such as `byte - 1` remain diagnostic controls.

## One current Clang identity, no relabelled history

Current CI, research, ABI matrices and both hash-cache transports consume the
reviewed 23.1.7 slice. Installation verifies the archive and actual binaries,
headers and sanitizer runtime behavior; stale or unsafe prefixes do not count
as a successful restore. The immutable publication identities are in
`engineering/toolchains/{agent-cache-lock,cache-lock}.json`.

Historical 23.1.5/23.1.6 measurements retain those versions. The previous
campaign's redundant JSON receipts are removed in favor of its compact merged
outcome and durable regression/design sources. New raw data belongs in ignored
scratch or hosted artifacts, not another checked-in evidence archive.
