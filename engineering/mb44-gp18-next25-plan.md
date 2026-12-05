# Object extents and bounded memory: next 25 work items

Base: `c8e57aa6a81d57cd9cf2ed6e561a9f318a0f83ec` (merged PR #1234).
This batch does **not** recount that PR, PR #1232's 50 rules, or PR #1230.
A work item is the distinct semantic/proof/code-generation change below, not
an alias, target width, assertion, timing sample or tool invocation. Items
remain pending until their own implementation and adversarial controls land.

## Planned implementation ledger

| ID | Change and required boundary | State |
| --- | --- | --- |
| OE-01 | Object-size call arity, including explicit reserved prototypes and ordinary shadows | implemented; targeted checks passed |
| OE-02 | Object-size pointer/mode formal conversions, not unchecked operand indexing | implemented; targeted checks passed |
| OE-03 | Constant mode range and sema/lowering agreement | implemented; targeted checks passed |
| OE-04 | Refuse provenance through lossy or non-address-preserving casts | implemented; targeted checks passed |
| OE-05 | Never use the incomplete-array placeholder as a flexible member extent | implemented; targeted checks passed |
| OE-06 | Static VLA queries remain unknown, not the pointer-size placeholder | implemented; targeted checks passed |
| OE-07 | Dynamic VLA queries use the already-evaluated allocation extent | implemented; targeted checks passed |
| OE-08 | Recover object identity through address/dereference cancellation | implemented; targeted checks passed |
| OE-09 | Resolve complete-object offsets through pointer member access | implemented; targeted checks passed |
| OE-10 | Distinguish nested array element/subobject bounds from enclosing storage | implemented; targeted checks passed |
| OE-11 | Preserve genuine zero-sized complete objects | implemented; targeted checks passed |
| OE-12 | Saturate known out-of-range extents without wrapping | implemented; targeted checks passed |
| OE-13 | Resolve selected constant conditional/choose-expression object paths | implemented; targeted checks passed |
| OE-14 | Merge static conditional upper/lower extent proofs conservatively | implemented; targeted checks passed |
| OE-15 | Dynamic conditional extents preserve selected-arm evaluation | implemented; targeted checks passed |
| OE-16 | Dynamic pointer offsets use checked type/stride/range reasoning | implemented; targeted checks passed |
| OE-17 | Compose counted-by extents with offsets without fabricating static sizes | implemented; targeted checks passed |
| OE-18 | Preserve unevaluated query effects and volatile/atomic refusal boundaries | implemented; targeted checks passed |
| BM-19 | Source-only memchr observations become a single-byte test; refuse any other surviving use | implemented; targeted execution/mechanism checks passed |
| BM-20 | Exact-range short memory ordering, unsigned-byte lexicographic semantics | implemented; targeted execution/mechanism checks passed |
| BM-21 | Larger equality-only memory compares with explicit target/code-size budgets | implemented; targeted execution/mechanism checks passed |
| BM-22 | Balanced equality reduction and in-bounds overlapping terminal chunks | implemented; targeted execution/mechanism checks passed |
| BM-23 | Dynamic bound on a known string becomes an unsigned length clamp | implemented; targeted execution/mechanism checks passed |
| BM-24 | Dynamic bound on a known raw search becomes a guarded known offset | implemented; targeted execution/mechanism checks passed |
| BM-25 | Short proven-literal search with a dynamic byte needle; preserve first match and embedded NULs | implemented; targeted execution/mechanism checks passed |

## Choice and acceptance discipline

The first three reproduced defects are a VLA being reported as eight bytes,
an incomplete flexible array as eight bytes, and a pointer narrowed through
an unsigned byte retaining the original array's extent. The old compiler is
preserved outside Git for differential checks.

Object-query work will keep provenance and value arithmetic separate. Reading
an initializer is not a sound general pointer-flow analysis. A bounded AST
proof can safely improve direct object expressions without pretending to solve
arbitrary aliasing, escaped allocations or interprocedural dynamic size.
Where GCC/Clang optimization-time precision differs, compare contractual bounds
and independently known extents rather than manufacture exact-output parity.

Memory expansions must preserve the existing library-policy and ABI gates,
argument evaluation, original access range and target alignment constraints.
Straight-line widening, guarded expansion and retained libc calls will be
compared; extra instructions alone are not a speed claim. Size optimization,
pass-disable controls and adversarial length/binding/overlap/page-tail cases
remain required. An unprofitable proposal is not silently shipped to meet a
count; report it and choose another substantive item.

Use exact GCC 16.2, Clang 23.1.7 and Intel-PPA ICX 2026.2 for comparative work.
Local compiler builds use fastbuild, eight GiB swap and warnings-as-errors.
Only targeted local tests are allowed. Hosted CI, exact-tree vendor research,
latest-main rebase and strictly replayable `ms178-1.patch` are final gates.
Raw current measurements belong in ignored scratch/hosted artifacts, not a
new historical JSON archive. Neither this plan nor passing tests asserts
universal optimality, exhaustive defect absence or outside expert approval.

## Current object-extent slice

All 18 OE items and seven BM items are implemented with targeted checks;
final-head hosted acceptance remains pending. The object gate passes **152 native/m32/freestanding execution
cells, 1,020 diagnostic comparisons and seven mutation controls**. It keeps
candidate precision mandatory even at O0, while marking GCC/Clang precision
and warning-policy differences instead of claiming universal output parity.
The neighboring alloca gate and four counted-by/padding runs also pass. A GDB
read-watchpoint run entered the query function with volatile and atomic
watchpoints armed and exited normally without either read.

The implementation separates complete layout from provenance, uses cached
VLA allocations, carries counted-by sources through constant prefixes, and
checks signed offset direction without forming a runtime out-of-range pointer.
Static conditionals merge upper/lower bounds; dynamic alternatives read only
the selected arm's count/index. A 64-step provenance limit and a 128-node
planning budget refuse unsupported queries before partial IR emission.
Mode conversion is a sema decision, but its ordinary argument effects are
still evaluated; only the pointer query is unevaluated. Non-finite immediate
conversions and hidden unary volatile/atomic reads have negative controls.

This is direct-expression reasoning, not general pointer-flow analysis.
Optimization-created mode constants beyond the supported proof remain a
precision limitation; GCC may even discard invalid-mode calls at O2, which
is not permission to bypass the documented 0–3 constraint. No object-query
runtime speedup is claimed. Final-head hosted CI remains the acceptance gate.

## Pre-change memory choices

The proposed memmove item was dropped: the baseline already buffers a
15-byte overlap-safe move, including after wrapper inlining. BM-19 now
addresses the independently reproduced `memchr(p,c,1024)==p` observation gap.
BM-25 is restricted to **proven literal storage**, not a speculative widened
load from an unknown search buffer.

Before changing the memory pass, nine randomized paired rounds compared
unchanged library expressions, C prototypes, GCC 16.2 and Clang 23.1.7 on
`Intel(R) Xeon(R) Processor @ 2.60GHz`, pinned to one available CPU. The
same GCC-built driver checked every input and timed 64 calls per pass. Ratios
below are prototype/baseline medians across four distributions, **not gains
from the compiler changes**; ICX is still a hosted-only comparison.

| Prototype | Paired ratio range | Decision |
| --- | --- | --- |
| Source-only memchr observation | 0.231–0.451 | Implement with an all-uses proof |
| Swapped-word eight-byte ordering | 0.443–0.520 | Prefer to byte-by-byte branching |
| 32-byte equality | 0.690–0.865 | Consider x86-64 speed mode only |
| Overlapping-terminal 15-byte equality | 0.878–0.927 | Replace peeled tails on x86-64 |
| Known-string dynamic length clamp | 0.357–0.474 | Implement unsigned clamp |
| Known raw-search offset / dynamic bound | 0.360–0.440 | Implement guarded offset |
| Short literal / dynamic needle selects | 0.431–0.521 | Bounded first-position selects |
| 64-byte equality | 0.957–1.427 | **Reject**; keep library call |

The 64-byte prototype grew from 29 to 264 symbol bytes and regressed three
distributions; it is not a larger-budget success. Balanced/linear 32-byte C
prototypes both emitted 125 bytes, so balancing alone is not a separate work
item or a demonstrated gain. Terminal overlap is the distinct BM-22 change.
Final generated-code costs, effects, guarded tails and native timings must
still be checked after the actual pass implementation. Cross-target execution
will establish correctness only, not native non-x86 profitability.

## Current bounded-memory evidence and follow-up

The seven BM rules and their refinements pass **93 native/m32/four-ISA
executions, 510 mechanism/policy checks, three scoped-ISA diagnostics and six
mutation controls**. Guard pages cover 21 equality lengths, both ends of the
accessible page and 16 alignments. The 29 library-fold, 16 driver-pipeline and
49 focused CFG units pass. Fastbuild and warnings-denied Clippy pass. The
neighboring null policy and vectorization gates pass, as do all 1,298 legacy
SSE permission/legality compiler legs across both x86 ABIs, with zero skips.

The shared CFG repair removes PHI inputs for dropped live edges, retaining
coincident asm-goto edges. Function-local SSE grants now lift only the
corresponding final-assembly fence: neighbors and top-level text remain
checked, and an SSE1-only grant never lifts SSE2. Exact GCC/Clang compilation
and execution cover local SSE2 under each of `-mno-sse`, `-mno-sse2` and
`-mgeneral-regs-only`, including O0/O2/O3/Os.

The follow-up prototype screen used eleven paired rounds on the same Xeon:

| Shape | Previous candidate / packed prototype time | Decision |
| --- | --- | --- |
| 31-byte equality | 1.284–1.311 | Exact-range SSE2 packets |
| 32-byte equality | 1.296–1.339 | Exact-range SSE2 packets |
| 64-byte equality | 1.655–2.376 | Packed path, **not** the rejected scalar expansion |
| Literal dynamic needle | 0.824–0.833 | Reject packed search; retain selects |

These are **alternative-screen results**, not timings of the refined compiler.
The packed equality rule requires resolved per-function SSE2 permission,
x86-64, speed optimization and a constant 17–64 byte bound. Its terminal
packet ends exactly at the range boundary; balanced ANDs feed one movemask.
The independent scalar budget stays 32 bytes. Equality at 128 bytes is the
retained-call/unchanged-text timing control; 64 bytes no longer is.

A critical-path audit also rejected deriving nonnullness merely from a
load. Unknown-source head queries retain pointer semantics, including the
null comparison. Proven literal storage can directly replace all Eq/Ne
readers with a byte predicate, with no load or pointer select. IR and final
assembly controls enforce the distinction, explicit `-fno-delete-null-pointer-checks`
is inert, and a direct-byte mutation is detected by the policy ratchet.

The expanded gate took **18.10/18.37/18.02 seconds** locally; 18.37 seconds is
registered in the lighter CI shard. The eleven-case delivered-code harness
now includes scalar/SSE2 and literal-head comparisons, and preserves paired
raw samples, checksums, code hashes, dispersion and bootstrap intervals.
New delivered-code timings and final-head hosted acceptance are still pending.
Hosted portable/native research requires exact GCC 16.2, Clang 23.1.7 and
Intel-PPA ICX 2026.2. Neither QEMU execution nor kernel timings establish
whole-application or native non-x86 profitability.
