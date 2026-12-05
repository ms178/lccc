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

The new O2 policy is x86-64-only, capped at four iterations and conditional on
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
must fail. The codegen control requires four guarded refinements without
callee-saved pushes in the canonical O2 kernel; its disabled and size controls
retain one word comparison. Cross execution checks values, not speed.

`measure_bounded_scan.py` uses one GCC-built driver object for all arms,
randomized paired rounds on one pinned CPU, exact checksums and guarded loads
before timing, and early/late/equal/mixed distributions. It records compiler
hashes, object sizes, controls and all samples in scratch or hosted artifacts.
An error retains an explicitly incomplete record and cannot earn a timing
verdict. Whole-program gzip/LZ4/Huffman comparisons are separate from this
kernel: neither static instruction counts nor a kernel win establish a
compression-throughput win.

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

The alignment verdict is carried from sema to lowering. This matters at O0:
`__builtin_constant_p(const_object)` can select a different arm in an immediate
context than in the general initializer cache. Re-evaluating an accepted
alignment once produced an unresolved call to `__builtin_alloca_with_align`.
The sparse verdict map uses source spans so initializer canonicalization can
clone expressions without losing the decision. An invalid lowering-only
immediate emits a diagnostic rather than falling through to a library call.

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
