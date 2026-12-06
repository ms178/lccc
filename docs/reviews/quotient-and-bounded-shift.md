# Private quotient observations and bounded one-hot OR

This change follows LLVM reports [238952](https://github.com/llvm/llvm-project/issues/238952)
and [244101](https://github.com/llvm/llvm-project/issues/244101). It is not completion of
the larger missed-optimization audit. Collection totals, historical reviews and
unsupported LLVM flags are not evidence of 200 completed LCCC audits.

## Proof and placement

For unsigned `x`, nonzero `y`, and `T = 2^k`,

```
floor(x / y) >= T  <=>  x >= T*y  <=>  (x >> k) >= y
```

The middle product is a mathematical integer, **not** a wrapping machine
multiply. Shifting the numerator is correct even when doubling the divisor
would overflow. It also avoids making profitability depend on a zero-extended
divisor. The matcher accepts the four ordered unsigned predicates in either
operand order, translating strict thresholds before requiring a power of two.
It refuses zero/one thresholds, signed or mismatched widths, potentially zero
divisors, and quotients with another observer. A known-one bit is an explicit
nonzero certificate; division's undefined domain is not used to invent one.

For a bounded unsigned shift of a one-hot constant, `p = C << n` is either
one-hot or zero. Therefore `p | -p == -p == (-C) << n`, including when the bit
shifts out. The count retains its type and must be proven below the word width.
Both the original shift and negation must become dead. This does not introduce
a signed left shift of a negative value.

Both matchers live in the existing bounded fact/idiom pass. Comparison folding
has its own dispatcher helper instead of expanding an already large function.
A failed range-shift query restores the saved query fuel before the ordinary
known-bit query; a budget regression test pins that behavior. There is no
unbounded recursion, new global cache, target-specific IR or whole-pass disable
standing in for a pre-change compiler.

## Alternatives rejected

- Divisor doubling needs an extra overflow/range proof. Numerator halving
  handles both narrow and full-width nonzero divisors without that limitation.
- The related shifted-field extraction (238695) and one-hot XOR (245520)
  rewrites were removed after scalar-call regressions despite promising
  streaming results. Their fixtures remain refusal controls.
- All-ones subtraction for bit-clear (247074) was not retained: smaller-looking
  algebra changed x86 memory/bit-test lowering unfavorably in earlier trials.
- A general one-hot recognizer adds proof cost beyond the motivating OR shape.
  The issue discussion identifies the shifted constant as the relevant
  dlmalloc pattern; it does not establish a benefit for arbitrary producers.

## Reproducible native kernel pricing

`scripts/benchmark_quotient_observations.py` compiles the **same source** with
immutable main/candidate LCCC binaries, a second main control, GCC **16.2.0**,
and Clang **23.1.7**. One GCC-built driver checks every output before timing.
Five separately compiled kernels share each executable. Three object orders,
64-byte function alignment, rotating/reversing run order, four input patterns,
a full warmup and CPU affinity reduce measurement/layout bias. Raw paired
samples, compiler/source hashes and linked kernel addresses are written outside
Git. The runner refuses missing samples, nonpositive times and compiler warnings.

Example (use distinct, frozen compiler builds; both built with fastbuild and
`LCCC_SWAP_SIZE=8G`):

```sh
python3 scripts/benchmark_quotient_observations.py \
  --baseline /path/to/main/lccc --candidate /path/to/candidate/lccc \
  --gcc gcc-16 --clang /path/to/clang-23 \
  --pairs 21 --repetitions 1024 \
  --output .scratch/quotient-pricing.tsv
```

Current measured source heads are main `ccfd8dbb75b3` and candidate
`eebe4543f646`. Native host: virtualized Intel Xeon, family 6/model 106, affinity
CPU 0. Each observation below is the range of **median paired elapsed-time
ratios** across three layouts and four patterns, with 21 pairs and 4096 × 1024
calls/elements per sample. Lower is better; these are not application timings.

| Kernel | Scalar candidate/main | Streaming candidate/main | Main-control/main range, both modes |
| --- | ---: | ---: | ---: |
| Quotient, zero-extended 32-bit divisor | 0.3965–0.4096 | 0.1981–0.2022 | 0.9839–1.0323 |
| Quotient, full-width divisor | 0.3959–0.4109 | 0.1984–0.2029 | 0.9849–1.0345 |
| One-hot OR | 0.9901–1.0054 | 0.7463–0.7560 | 0.9820–1.0180 |
| Unchanged arithmetic control | 0.9935–1.0087 | 0.9845–1.0083 | 0.9905–1.0169 |

The quotient timing sources use `y | 1` as the nonzero certificate. Correctness
coverage separately exercises every certificate bit and even divisors; the
performance table does not pretend to price every possible divisor producer.
The OR scalar result is neutral within the controls, not a scalar speedup.
Clang's unchanged streaming control is faster (0.5188–0.5351/main); the results
do not establish general superiority over the reference compilers. Local ICX
performance was not measured; hosted authenticated ICX correctness is separate.

## Application and compilation boundaries

A pinned dlmalloc 2.8.6 copy from ARMmbed commit
`8a73d769483b2f87f74f4f441245f98d5d8860d3` was compiled with identical
lockless-mspaces configuration and two warning-clean source adaptations for all
comparators. Its original SHA-256 is
`8ac706591715b977b035b69e96358af085090fc2aaa8d7d2fbc95a1c68f2c73c`.
A fixed-arena allocation/reallocation/free trace checks preserved boundary bytes
and checksums across three size distributions. Main and candidate emitted
**identical assembly**. The 21-pair candidate/main timing medians were 0.9954,
0.9930 and 1.0005, while the independent main control was 1.0012, 0.9994 and
0.9924. There is **no allocator speedup to attribute to this change**.

Fifteen paired compile-only observations (one discarded warmup, fixed affinity)
on that allocator and a 384-function integer fact-query stress source produced
candidate/main medians of 0.9850 and 0.9910. Assembly was identical across main,
pre-dispatch-repair `b089477`, and candidate for both sources. This gives no
observed compile-time regression in these two workloads, not a general
compile-time guarantee. Raw sources, commands and samples remain in the current
replay archive rather than adding historical JSON dumps to the repository.

Native x86 timing does not predict AArch64, i686 or RISC-V profitability. Cross
execution, mutation refusal, IR/SSA/register-allocation checks and hosted CI are
correctness gates, not native cross-ISA performance evidence. Final-head hosted
CI and the per-report audit join remain separate release requirements.
