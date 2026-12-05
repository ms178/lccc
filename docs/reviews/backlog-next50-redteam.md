# Bounded library folds: design and adverse-case review

This is an engineering review with executable evidence, not an external-team
approval or a claim that the optimizer is defect-free. The 50-rule ledger is
in [backlog-next50-ledger.md](backlog-next50-ledger.md). Hosted final-head
acceptance is still pending; local partial comparisons are not substituted
for the required exact GCC/Clang/ICX gate.

## Newly reproduced correctness failures — repair validation pending

The full hosted audit of head `4e5bbefb6f1c` failed, despite the earlier
focused results below. The candidate's new small comparisons exposed two
pre-existing downstream defects; disabling this pass would hide, not repair,
them. GDB traced an i686 ECX value clobber after a late pointer spill. The
allocator now revalidates final homes to a monotone whole-class fixpoint,
after hot-web steals, overlap repair and explicit bisection drops. A one-shot
scan is insufficient because demoting a load destination can change another
load's scratch requirements. Non-i686 targets return immediately.

`maskfacts` also treated internal binary128 constants as x87 memory images.
The repair refuses F128 stores/loads as well as LongDouble constants, so
zero and scalar-copy spellings cannot bypass the type guard. Segment
overrides cannot name the proven alloca. A new direct snapshot test found a
third defect: a scalar load observed a write made after that load. Producer
coordinates now anchor scalar/vector/computed-intrinsic images; ambiguous
SSA definitions have neither a definition fact nor a producer coordinate,
even after a third redefinition. These are correctness repairs, not extra
effects in the 50-rule ledger.

The original runtime failures have clean baseline/GCC/disabled controls.
New whole-pipeline matrices cover optimization/data-model/PIC combinations,
and the four-ISA gate now executes every long-double value byte (excluding
unspecified x87 padding). Results for this repair are still pending; the
historical assertion-corpus detail is transport-blocked and remains a
separate acceptance obligation. No claim that all defects have been found
or that any implementation is universally optimal is made.

## Design decisions and alternatives

- **Placement:** post-inline IR folding finds both ordinary and explicit
  builtins after argument evaluation. Frontend-only rewriting would miss
  inlined/literal-offset facts and risks deleting argument effects. A separate
  pass has a real same-source disable control and leaves the existing literal
  comparison pass, including nonzero `strncmp` magnitude refusal, alone.
- **Facts:** only unique literal/copy/native-width offset definitions, with a
  64-edge bound, checked arithmetic and bounds for every intermediate pointer.
  Loads, mutable objects, arbitrary casts and phi guesses are not facts. A
  whole-function pointer fixed point/cache was rejected: no measured benefit
  warrants its invalidation/dominance complexity. Sparse actual-definition
  storage avoids trusting an arbitrary cached maximum ID.
- **Allocator:** an adversarial stale-cache test first panicked, and a
  near-maximum cached ID caused a 206,158,429,776-byte allocation attempt.
  Both failures were reproduced in the compiled pre-fix unit binary. Facts
  now handle sparse IDs and inline-asm definitions, and fresh IDs come from
  `sound_next_value_id()`. Near-overflow expansion is refused. The new tests
  pass and spans/inline IDs survive reverse `BasicBlock::splice_inst` edits.
- **Search cost:** substring folding uses a linear prefix-table algorithm,
  rather than repeatedly testing a long needle at every offset. Exhaustive
  binary-alphabet words and a 131,072/65,536-byte repeated-prefix adversary
  check results. Set searches use a 256-byte membership table, not nested
  scans of accept/reject strings. No source-size-dependent quadratic search
  is introduced by these operations.
- **ABI and policy:** no spelling-only recognition; require the published
  original-call permission and exact scalar/default-CC prototype. Aggregate,
  vector/F128, variadic mismatch, fastcall and regparm metadata refuse.
  `strlen`/`strchr` replacements also need separate synthesis permission.
  Musl's `strchr -> __strchrnul -> strlen` public dependency was found during
  source review and added before acceptance. Defining or redirecting the
  reached symbol blocks synthesis throughout the TU. Explicit builtins do
  not bypass the replacement policy.
- **Full values versus predicates:** byte-length and XOR/OR equality
  rewrites require every surviving observation to be an integer equality or
  inequality with zero. Returns, copies, casts, stores, ordered comparisons,
  phis and other users are not accepted. One-byte ordering uses unsigned-byte
  promotion. No sign-equivalence argument permits changing an observed
  `strncmp` literal magnitude.
- **Writes and I/O:** copies write exactly their required extent, including
  zero padding, and return the required destination/end pointer. Formatting
  admits only a percent-free literal, exact `%s` of a literal, or exact `%c`;
  bounded output returns the full count even when only a NUL or no byte can
  be written. No general printf parser or locale inference was added.
  Zero-element I/O keeps argument evaluation and changes neither buffers nor
  stream EOF/error/position. Lowering gives a Void `free` call a dummy result;
  deleting it requires proving that result unused, not assuming no result.

## Expansion limits and measured tradeoffs

The byte budget is 16 normally and four for size optimization. x86-64/i686
use at most 8/4-byte unaligned chunks; AArch64/RISC-V use individual bytes
because this pass does not own a strict-alignment proof. These are bounded
cost/safety choices, not a universal hardware-optimal threshold.

The initial native budget screen separately measured 1/2/3/4/8/16/17/32-byte
padding/end-copy/equality shapes. Every expanded 1–16-byte case improved
(candidate/disabled median 0.238–0.499). At 16 bytes the aligned follow-up
measured padding 0.250, raw end-copy 0.357 and equality 0.416. The 17/32-byte
forms remain calls; no unmeasured larger expansion was adopted.

**Adverse evidence is retained:** three unchanged-call controls in the first
mixed-layout budget executable measured 5.1–8.2% slower. A separate experiment
aligning each function to 64 bytes put all six retained-call controls at
0.994–1.002 with the same semantics; it did not change production alignment,
the gate threshold or the failed first receipt. This establishes layout
sensitivity, not permission to delete inconvenient samples. The selected
50-rule gate itself passed both local experiments without a regression.

ELF function text for the 60 correctness fixtures (baseline → candidate):

| Target | O2 | Os |
|---|---:|---:|
| x86-64 | 1,506 → 562 B | 1,506 → 634 B |
| i686 | 3,311 → 1,114 B | 3,311 → 1,257 B |
| AArch64 | 2,312 → 1,204 B | 2,312 → 1,080 B |
| RISC-V | 1,944 → 984 B | 1,944 → 848 B |

This is function text, not total executable size; shared literals are not
included. There are local growth cases: the eight-byte equality form grows
32→136 B on AArch64 and 28→122 B on RISC-V; Os keeps the original call.
Some shorter RISC-V end-pointer and NUL-search forms also grow. Cross-target
execution proves the bounded semantics, **not target-native performance**.
Native ARM/RISC-V timing, larger copy windows and a richer alignment/cost
model remain follow-ups; no universal speedup is asserted for those targets.

The portable local all-effect TU compiles at 0.864× disabled-pass median;
gzip/Expat compile controls are 1.005/0.995 with identical emitted objects.
The canonical six-workload control screen preserves outputs and shows no
attributable application improvement. Historical Huffman/comparator/SQLite
rankings were remeasured rather than relabelled as wins of this pass.

## Red-team evidence and limits

- 22 focused Rust units, plus 108 policy-related units after the synthesis
  inventory expansion. The two existing policy tests that still asserted
  `strlen` was *not* synthesizable first failed on CI and locally; they now
  test the new policy plus a genuinely out-of-table `sqrt` withdrawal. No
  coverage was deleted to make the expanded inventory pass.
- Native generated values, exact buffers, stream state, zero/full-value
  observers, all 256×256 byte comparison pairs, converted needles and
  evaluated argument effects. Current-main/candidate O0/O2/Os and the
  disabled O2 arm execute on all four ISAs: 28 runs, with a separate O0
  helper object on the freestanding targets. Native real-libc testing is
  independent of that bounded helper.
- Protected pages on both sides of input/output regions exercise exact
  2/3/7/8/9/15/16-byte equality ranges, every mismatch position, padding,
  end pointers, literal/character formatting and zero-byte output. The
  entire writable page is checked for unexpected writes, and source pages
  are verified unchanged.
- One compound **compiled** mutation alters constant/offset results,
  equality observations and byte ordering, and omits replacement/free
  transformations. All 60 witnesses detect it: 54 wrong-value exits and
  six mechanism-only failures, covering all 50 groups. Production source
  and all six executable hashes were restored exactly, then the native
  gate was rerun successfully. This is not 50 independently isolated
  mutation builds, nor a mutation of every conceivable defect.
- GDB 18.1 stops at the optimized bounded end-copy, resolves its source line,
  unwinds into the common driver and observes normal exit 0. `readelf`
  decodes the emitted frame records. This GDB build lacks Python scripting;
  the accepted check uses its CLI exit-code convenience variable. `objtool`
  and `pahole` are not installed here. No stack/struct-layout change is made;
  their successful execution is **not** claimed.
- Exact local Clang/ICX downloads remain transport-blocked. The hosted lane
  provisions verified Clang 23.1.6 and authenticated Intel ICX 2026.2.x;
  missing versions, diagnostics, bad checksums or runtime failures are hard
  errors. ICX's historical stencil exception does not apply to these tests.
- No full local CI suite was run. Final acceptance requires latest-main,
  all final-head hosted jobs and a warning/failure annotation audit, not
  just the targeted local results above.

All raw samples and adverse receipts are in
`engineering/evidence/backlog-next50/`; the evidence README maps their scope.
