# Next-50 campaign: measured selection and acceptance

Base: `dfb6a4e523fa0aa6e92cb0746b3d8571cbd3f357`, tree
`d9490c04839d012c6d1c6c91a9930ac39ce9aa23` (merged PR #1230).
This is a **new campaign**, not the prior 25-effect delivery in
`backlog-50-plan.md`. The target is 50 distinct new effects. Selection is
still being screened; the number of test cases, function aliases, target
widths and assertions is **not** a completion count.

## Selection method

1. Reproduce a current-main gap; historical ratios and blanket missing-feature
   inventories are hypotheses, not evidence of a remaining defect.
2. Prefer bounded runtime work under MB-44 / the §8 performance programme and
   GP-18's builtin contract. Preserve those parent programmes until their
   entire acceptance criteria are demonstrated.
3. Choose the simplest semantics-preserving implementation. No broad alias
   precision, speculative reads, FP relaxation or register-allocation rewrite
   to obtain a microbenchmark win.
4. For every accepted effect, retain a baseline witness, positive runtime and
   mechanism checks, nearby refusal/side-effect/policy controls and a compiled
   disable/mutation witness. An alias or another integer width is coverage,
   never an additional effect.
5. Measure native generated-program runtime separately from compiler work;
   retain all raw samples, code hashes, order/affinity, durations and failures.
   GCC 16.2.0, Clang 23.1.6 and authenticated Intel ICX 2026.2.x are required for
   the final comparison. Partial local screens are explicitly nonfinal.

## Initial measured shortlist (not a selected-50 completion claim)

Current-main/GCC 16.2 `-O2 -Wall -Wextra -Werror` compilation finds call
elimination opportunities in:

- Literal `strnlen`, `strchr`, `strrchr`, `memchr`, `strstr`, `strpbrk`,
  `strspn`, `strcspn`, and offset-address `strlen`.
- Reflexive comparisons (`strcmp` / `strncmp` / `memcmp` / `bcmp`, grouped),
  reflexive `memmove`, and zero-length scan/copy/concatenation identities.
- Empty substring / set / append arguments.
- Small `mempcpy`, literal string copies and bounded copies, byte comparisons,
  and literal formatting. These later candidates require separate write,
  padding, returned-end-pointer, bounds and interposition review before use.

Already-working zero `memcpy` / `memmove`, small `memset`, stdc/generic bit
builtins and the previously completed diagnostics are excluded. GCC itself
rejects the screened `__builtin_memrchr`, `__builtin_rawmemchr`, and
`__builtin_strchrnul`; those probes are not GCC-parity gaps. A suspected
`_Float64x` parser problem was refuted: the preprocessor's existing format
mapping gives the correct 16/12/16/16-byte sizes on all four drivers.

## First implementation design

A bounded `library_fold` pass runs at the existing post-inline library-fold
point at optimizing levels only. `CCC_DISABLE_PASSES=library_fold` is the
same-source control. The older literal compare fold and its deliberately
conservative `strncmp` magnitude policy remain unchanged.

Facts come only from unique definitions of literal addresses, copies and
constant byte offsets. Address proofs check intermediate bounds, integer
width, overflow, embedded NULs and high execution bytes. They do not read
mutable globals or use phi guesses. Each call must carry `assume_library`
and its exact standard IR prototype. Original argument evaluation remains
in IR. The first tranche introduces no new calls, loads or writes.

Alternatives: frontend-only folding misses post-inline literals; importing
LLVM's nonnull/inbounds assumptions would change LCCC's conservative UB
policy; a whole-function fixed-point pointer cache adds invalidation and
worst-case work without evidence. The initial bounded def walk avoids all
three. Actual compile cost and generated-program performance remain gates,
not conclusions from the static screen.

## Research provenance

Fetched via the GitHub API at the start of this campaign:

- LLVM `5befb05ad26cfc78fb4c2f0094c6fa1f8bf7a5fb`,
  `llvm/lib/Transforms/Utils/SimplifyLibCalls.cpp`, SHA-256
  `e268e0758895c1d1a3a5b59c4a63693caea0d9794825aafae316cef6af5fa6c7`.
- GCC `4f76e6b8a24153d1a93a7c7441c3a08bdc5c2bb3`,
  `gcc/gimple-fold.cc`, SHA-256
  `be86a5b8bfbca96dd457e97dd85943ec77d4cb71817c074b4cc331b741198200`.

These sources inform boundary/alternative review; they are not LCCC test
results or proof of optimality. Source payloads and generated artifacts stay
in ignored storage. Only compact reproducible evidence belongs in Git.

## Delivery gates

Fastbuild compiler/linker, 8 GiB swap, targeted local tests only (no full
local CI); warning-free build/fmt/Clippy; adversarial regression and supported-
architecture audit; runtime and compiler-cost controls; latest-main rebase;
new PR and current-head hosted CI/annotation audit; a verified, nonempty
base-to-head `ms178-1.patch` with archived snapshots after validated fixes.

The old `ms178-1.patch` is the finished previous delivery. Do not relabel that
artifact as this campaign or replace it with an empty baseline diff.
