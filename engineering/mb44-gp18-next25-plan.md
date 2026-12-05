# Object extents and bounded memory: next 25 work items

Base: `c8e57aa6a81d57cd9cf2ed6e561a9f318a0f83ec` (merged PR #1234).
This batch does **not** recount that PR, PR #1232's 50 rules, or PR #1230.
A work item is the distinct semantic/proof/code-generation change below, not
an alias, target width, assertion, timing sample or tool invocation. Items
remain pending until their own implementation and adversarial controls land.

## Planned implementation ledger

| ID | Change and required boundary | State |
| --- | --- | --- |
| OE-01 | Object-size call arity, including explicit reserved prototypes and ordinary shadows | pending |
| OE-02 | Object-size pointer/mode formal conversions, not unchecked operand indexing | pending |
| OE-03 | Constant mode range and sema/lowering agreement | pending |
| OE-04 | Refuse provenance through lossy or non-address-preserving casts | implemented; targeted checks passed |
| OE-05 | Never use the incomplete-array placeholder as a flexible member extent | implemented; targeted checks passed |
| OE-06 | Static VLA queries remain unknown, not the pointer-size placeholder | implemented; targeted checks passed |
| OE-07 | Dynamic VLA queries use the already-evaluated allocation extent | pending |
| OE-08 | Recover object identity through address/dereference cancellation | implemented; targeted checks passed |
| OE-09 | Resolve complete-object offsets through pointer member access | implemented; targeted checks passed |
| OE-10 | Distinguish nested array element/subobject bounds from enclosing storage | implemented; targeted checks passed |
| OE-11 | Preserve genuine zero-sized complete objects | implemented; targeted checks passed |
| OE-12 | Saturate known out-of-range extents without wrapping | implemented; targeted checks passed |
| OE-13 | Resolve selected constant conditional/choose-expression object paths | pending |
| OE-14 | Merge static conditional upper/lower extent proofs conservatively | pending |
| OE-15 | Dynamic conditional extents preserve selected-arm evaluation | pending |
| OE-16 | Dynamic pointer offsets use checked type/stride/range reasoning | pending |
| OE-17 | Compose counted-by extents with offsets without fabricating static sizes | pending |
| OE-18 | Preserve unevaluated query effects and volatile/atomic refusal boundaries | pending |
| BM-19 | Bounded overlap-safe memmove expansion, all loads before stores | pending |
| BM-20 | Exact-range short memory ordering, unsigned-byte lexicographic semantics | pending |
| BM-21 | Larger equality-only memory compares with explicit target/code-size budgets | pending |
| BM-22 | Balanced equality reduction and in-bounds overlapping terminal chunks | pending |
| BM-23 | Dynamic bound on a known string becomes an unsigned length clamp | pending |
| BM-24 | Dynamic bound on a known raw search becomes a guarded known offset | pending |
| BM-25 | Short multi-byte memory search with first-match and exact-range proofs | pending |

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

## First correctness slice

The dedicated object-size gate passes 40 native/m32/freestanding execution
cells across four optimization modes and detects three independent corrupted
answers (narrowed pointer, VLA and flexible member). GCC 16.2 at O0 sometimes
returns the conservative unknown value for a negative constant offset; that
is not a finite wrapped extent. Clang's unevaluated-comma precision differs
from GCC's, so that GNU-specific assertion is explicitly separated.

The production path now separates complete type layout from proven object
extent, refuses lossy cast chains, follows actual member offsets and uses
the emitted global size for initialized flexible arrays. A 64-step proof
budget refuses pathological nesting. Original argument effects are never
emitted for a static query. No runtime speedup is claimed for these repairs.
