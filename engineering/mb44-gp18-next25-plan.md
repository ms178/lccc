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

The seven BM rules pass **50 native/m32/four-ISA executions, 304
mechanism/policy checks and four mutation controls**. Guard pages cover all
15 equality lengths and misalignments. The 27 library-fold units and 49
focused CFG units pass. The shared CFG repair removes PHI inputs for dropped
live edges, retaining coincident asm-goto edges; its new fixture initializes
both allocator counters so the verifier also checks that invariant.

The following **delivered-code** candidate/baseline paired median ratios
are from eleven native rounds on the same Xeon host and GCC-built driver.
The harness independently checks every distribution's integer checksum,
records raw samples/MAD/bootstrap median intervals and proves the intended
call/expansion path. These do not include ICX yet; the new hosted portable
and native step requires the exact GCC/Clang/Intel-PPA trio.

| Rule | Ratio range across four distributions | Baseline → candidate symbol bytes |
| --- | --- | --- |
| Source-only observation | 0.244–0.452 | 30 → 24 |
| Eight-byte ordering | 0.347–0.410 | 45 → 27 |
| 32-byte equality | 0.504–0.649 | 29 → 48 |
| 15-byte terminal overlap | 0.898–0.940 | 60 → 26 |
| Literal length clamp | 0.357–0.477 | 15 → 14 |
| Literal bounded search | 0.359–0.456 | 45 → 47 |
| Literal dynamic needle | 0.442–0.468 | 48 → 76 |

The rejected 64-byte scalar expansion stays rejected: its candidate and
baseline `.text` are byte-identical (29 bytes). Its noisy timing ratios are
not evidence of a changed implementation. The expanded regression gate costs
14.33/11.65/11.61 seconds locally; its measured worst case is registered in
the lighter CI shard, and both CI registration and research triggers are
checked programmatically.

Two remaining measured quality gaps drive the next refinement rather than
an optimality claim: head observations still construct a redundant pointer
select, and Clang's 32-byte equality is about 24% faster than the current
scalar expansion. A direct predicate and an SSE2 exact-range alternative
are being compared. Wide scalar expansion, speculative unknown-buffer loads,
unchecked ISA permissions and early-exit shapes that lose on mixed inputs
are not acceptable shortcuts. Whole-application and native non-x86
profitability remain separate open questions.
