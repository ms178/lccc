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
| BM-19 | Source-only memchr observations use a guarded single-byte fast path; preserve mapped-zero scans and refuse other uses | implemented; targeted execution/mechanism checks passed |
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

## Current bounded-memory evidence

The seven BM rules and their refinements pass **137 native/m32/four-ISA
executions, 574 mechanism/policy checks, three scoped-ISA diagnostics and eight
mutation controls**, including 20 native AVX2 cells. Guard pages cover 21
equality lengths, every pair of 64 cache-line offsets and all four combinations
of accessible-page ends, plus identical and partially overlapping ranges. The
focused library-fold, inliner-ISA, driver-pipeline and CFG units pass, alongside
fastbuild and warnings-denied Clippy. The neighboring library gate passes
2,159 checks; the null policy and vectorization gates pass, as do all 1,298
legacy SSE permission/legality compiler legs across both x86 ABIs. Counts of
executions, widths and refinements are not additional work items.

The shared CFG repair removes PHI inputs for dropped live edges, retaining
coincident asm-goto edges. Function-local SSE grants lift only their own
final-assembly fence; neighbors and top-level text remain checked. An SSE1
only grant never lifts SSE2. Exact GCC/Clang compilation and execution cover
local SSE2 under `-mno-sse`, `-mno-sse2` and `-mgeneral-regs-only`, including
O0/O2/O3/Os.

Eleven paired pre-change rounds chose SSE2 packets over scalar equality:
previous/prototype time was 1.284–1.311 for 31 bytes, 1.296–1.339 for 32,
and 1.655–2.376 for 64. Packed literal search was rejected (previous/packed
0.824–0.833). A second, native-only screen priced AVX2 **before** its lowering:
SSE2/32-byte-packet time was 1.119–1.160 for equality32 and 1.225–1.268 for
64, shrinking 39→24 and 69→39 bytes. These are alternative screens, not
measurements attributed to the later compiler.

The delivered packed rule requires x86-64, speed mode, resolved per-function
SSE2 and a constant 17–64-byte bound. Only exact **32/64** lengths use AVX2
when permitted; unmeasured overlapping wide tails keep SSE2. Every packet
stays in range; balanced ANDs feed one movemask, and AVX2 includes
`vzeroupper`. Generated vectors record their SSE2/AVX2 requirements for late
and transitive inlining. Direct IR tests exercise narrowing, granting and a
missing-dependency mutation; emitted-code tests cover feature ordering,
local grants/denials and native guard-page execution. The scalar budget
remains 32 bytes, with the 128-byte call retained.

A mapped-zero probe disproved the earlier pointer-select-only head rewrite:
a later match at address zero differs from no match. The delivered rule
checks the pointer first and retains the original scan on the zero edge.
QEMU i686 maps real guest zero without altering the host's mapping policy;
Eq/Ne, joins, repeated calls, loops, conversions and effects run against actual
libc. The old pointer-select shape is a failing mutation. Clang's optimized
builtin also violates this extension with `-fno-delete-null-pointer-checks`,
so mapped-zero vendor runs use actual libc, not that optimization as oracle.

Guard expansion is speed-only on x86, limited to four sites per function,
and refuses asm-goto/computed-goto or malformed provenance. Labels, values,
PHI edges and source provenance are transactional. Literal storage needs
neither a load nor a guard. GDB's byte-one read watchpoint stays silent on
the nonzero fast path. Restored interleaved reduction also removes an i686
six-spill regression: equality15 exactly matches the 94-byte baseline text,
SHA256 `39179c35e45c4a2cdefc75a53b0857d2ccd174088811ad9655e1cd1b7680a753`.
No speedup is attributed to that unchanged path.

### Delivered-code costs

The latest receipts use eleven randomized paired rounds on the same pinned
Xeon, exact GCC 16.2/Clang 23.1.7 and a shared GCC-built driver. A distribution
audit found that cycling all 256 bytes made supposedly late/absent searches
match earlier. The driver now checks actual first offsets **0, 1023, absent**
and a mixed set before timing; restoring the old cycle fails the check. These
receipts supersede all earlier head-distribution timings. Ratios are
**candidate/baseline**, ranges across four distributions, not across CPUs.
ICX remains a required hosted comparison, not a locally substituted compiler.

| Delivered shape | Portable | Native-tuned | m32 |
| --- | --- | --- | --- |
| Guarded head observation | 0.115–0.485 | 0.104–0.544 | 0.114–0.665 |
| Eight-byte ordering | 0.352–0.408 | 0.336–0.411 | retained path |
| Equality32 | 0.379–0.489 | 0.283–0.399 | retained call |
| Overlapping equality15 | 0.891–0.954 | 0.668–0.705 | identical text |
| Literal length clamp | 0.358–0.456 | 0.384–0.488 | 0.315–0.617 |
| Literal dynamic bound | 0.366–0.459 | 0.370–0.477 | 0.616–0.660 |
| Literal dynamic needle | 0.442–0.467 | 0.408–0.461 | 0.738–0.817 |
| Equality64 | 0.396–0.561 | 0.335–0.485 | retained call |
| Equality31 | 0.366–0.479 | 0.358–0.439 | retained call |
| Proven-literal head | 0.361–0.379 | 0.301–0.321 | 0.498–0.513 |
| Equality128 control | identical text | identical text | identical text |

Native equality32/64 emit **24/39 bytes**; their measured time versus the
narrow packed control is 0.822–0.871 / 0.800–0.841. Native guarded head grows
30→58 bytes (m32 64→100); its correctness-preserving guard is not removed to
match Clang's unsafe mapped-zero assumption. Vendor gaps remain explicit:
native literal-bound is 1.173–1.286 times Clang time, and equality64 spans
0.977–1.126. These kernel results do not establish universal vendor dominance.
Raw samples, code hashes, dispersion, bootstrap intervals and controls remain
in ignored scratch/hosted artifacts; unchanged text is never counted as a win.

Three expanded-gate runs took 32.11–33.64 seconds; the conservative
**33.64-second** cost is registered in the lighter CI shard. Final-head hosted
acceptance remains pending and requires exact GCC 16.2, Clang 23.1.7 and
Intel-PPA ICX 2026.2. QEMU proves correctness, not native non-x86 profitability;
whole-application, dynamic/large-scan and broader formatting gaps remain open.

### Scalar-result reduction audit

A 15-round pre-change alternative screen exposed a pre-existing allocator
classification gap: typed AVX `VTEST`/`VPTEST` returns were forced through a
stack slot when widened to 64 bits. The emitter already confines scratch to
reserved registers and lands via `store_rax_to`; the fix admits that exact
family to the existing x86-64 GPR contract, not arbitrary intrinsics or i686
emitters. All 15 family members now join the 48 existing emitter contracts,
each checked in both register pools. Fifteen compile-only widened-result
public-wrapper witnesses forbid the old frame; a new runtime corpus keeps six
independent GPR values live across every flag result. A direct raw-builtin
return had also passed on the pre-fix compiler, so the assembly gate now uses
the actual inline API path. All 15 public witnesses fail before the repair
and pass after it; direct-return success is not presented as a negative control.

The repaired XOR/test prototypes take **0.479–0.498 / 0.562–0.597** of their
own previous time for 32/64-byte equality, with **41→23 / 55→37 bytes**.
These are paired 15-round measurements of the same alternative before/after
the allocator fix, not gains attributed to the unchanged packed memory rule.
The delivered compare/AND/movemask still beats the repaired XOR/test on this
host, so the memory lowering is **not** switched. Literal-index alternatives
shrank text but did not establish a consistent LCCC runtime gain; they also
remain unshipped. A four-packet 128-byte alternative is priced separately;
the production 128-byte path remains a retained-call control until the
exact-trio, same-host measurements justify changing its budget.

Fastbuild, warnings-denied Clippy, the 126 emitter landing/scratch cases,
ISA-permission checks (121 explicit oracle verdicts, no skips), and six
native/i686 regression entries passed. The new flag/liveness corpus also
passes all 24 LCCC/GCC 16.2/Clang 23.1.7 × ABI × optimization cells; hosted
CI adds exact Intel-PPA ICX. The object gate remains 152 executions, 1,020
diagnostics and seven mutations after adding effectful constant-condition
queries. Fresh GDB read watchpoints stayed silent for both query metadata
and the head fast path; deliberate read mutations triggered exits 91/93.
`objdump` confirms the removed spill/frame. A subsequent rootless objtool build
from Linux v7.3 (commit `c03c1a14507dfaf8b856c2608f9ac216021fc222`), checked
against deliberately sound/broken stack objects, reports no diagnostics on
60 targeted LCCC/GCC/Clang objects across O0/O2/O3/Os. `pahole` is not
installed; no result from it is claimed.

A separately GCC-built driver also checks 65,280 candidate extent results
across ten signed/unsigned index types, six pointer forms/strides, four modes,
34 boundary values, both x86 ABIs and four optimization levels. The required
wide-index refusal remains intact on i686. Vendor comparisons cover their
in-range contract and mark unknown precision separately; overflowing or
out-of-object pointer expressions are not used as portable vendor oracles.

Hosted notices now preserve all eleven cases and both profiles inside the
annotation budget, with named columns, interval extrema, unchanged-text
controls and separate reduction alternatives. Raw distributions remain in
artifacts. All six retained/restored m32 controls are byte-identity checked.
This repair and added coverage are refinements, not extra quota items.
