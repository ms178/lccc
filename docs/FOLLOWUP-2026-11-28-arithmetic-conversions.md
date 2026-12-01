# A conversion has one result

Date: 2026-11-28. Found while checking the type of `__builtin_fabsf` for the
library builtins (PR #1211): the probe `(__typeof__(e))-1 > 0` said a
`float` was unsigned. The defects are in every target lccc has and are older
than the PR.

## What was wrong

C converts a value of one arithmetic type to another in one way (C11 6.3.1).
lccc does it in seven places, each written separately: the analyzer's
constant evaluator, the lowering's, the conversion of a static initializer,
the value recorded for a `const` object, two folders in the optimizer, and
the code that is emitted (with libgcc behind it). Nothing compared them.
Against GCC 16.2, with Clang 23.1.5 agreeing on every line:

| expression | GCC | lccc |
|---|---|---|
| `(float)-1 > 0` | 0 | 1: the integer was cut to the 32 bits of a `float` first, so `-1` was 4294967295 |
| `(float)0x100000001LL` | 4294967296 | 1 |
| `case (int)(float)-7:` | `case -7:` | `case 2147483647:` |
| `(long)(int)(long double)5.9L` | 5 | 0: a chain of casts was walked as if each were an integer of the cast's size |
| `(long long)(float)3000000000u` | 3000000000 | -1294967296 |
| `enum { e = (long double)1 > 0 }` on i686 | 1 | "not an integer constant": a 12-byte type matched no size |
| `(long long)(unsigned)2147483648.0` | 2147483648 | -2147483648 |
| `0xffffffffffffffffULL * 1.0` | 1.8446744073709552e19 | -1.0 |
| `16777217 + 0.0f` | 16777216 | 16777217: computed in `double` |
| `1 / 3.0f == 1.0f / 3.0f` | 1 | 0 |
| `9007199254740993LL + 0.0L` | ...993 | ...992 |
| `1.0L + 0x1p-63L != 1.0L` | 1 | 0: long doubles were compared as `double`s |
| `1e-4950L && 1` | 1 | 0 |
| `(_Float128)(((__int128)1 << 127) - 1)` | 2^127 | one unit in the last place below: cut, not rounded |
| `(long double)(2^127 + 2^63 + 1)` | rounds up | rounded down: to 113 bits, then to 64 |
| `(float)x`, `long x = 2^60 + 2^36 + 1`, at `-O2` | rounds up | rounded down: through `double` |
| `static unsigned __int128 x = -1;` | 2^128 - 1 | 2^64 - 1 |
| `static __int128 y = 0xffffffffffffffffULL;` | 2^64 - 1 | -1 |
| `static double d = (unsigned __int128)1 << 127;` | 2^127 | 0.0 |
| `const unsigned long u = 1e19;`, then `u` | 10000000000000000000 | 9223372036854775807 |
| `(_Float128)(unsigned char)255.5` | 255 | 2^64 - 1 |
| `(long double)x`, `__int128 x`, at run time | the value | 0, for every `x` |
| `(long)(long double)x`, `__int128 x` | the value | an internal compiler error |
| `(_Float128)(unsigned short)c`, `signed char c = -128` | 65408 | 4294967168 |
| `(_Float128)x`, `long x`, on i686 | the value | half of the argument was the stack |

## The comparison

`scripts/arithmetic_conversion_matrix.py` writes every source type with
values at its edges (the bounds of each width; the first integers a `float`,
a `double`, an x87 long double and binary128 cannot hold, with the
neighbours of their midpoints; fractions on both sides of each integer
bound) converted to every target type, alone and through a second type on
the way. Each row is put in seven places:

| cell | form | who converts |
|---|---|---|
| static | `static T s = (T)V;` | the lowering's evaluator |
| enumerator | `enum { e = digest((T)V) };` | the analyzer's evaluator |
| expression | `(T)V` in a function | either |
| initializer | `static T i = V;` | the initializer's conversion, as if by assignment |
| const | `const T c = V;`, then `c` | the value recorded for a const object |
| propagated | `(T)p`, `p` a local that holds `V` | the optimizer's folders |
| run time | `(T)v`, `v` volatile | the emitted code and libgcc |

Every cell of lccc's must be the value GCC folds the row to. A conversion is
one correctly rounded operation, so the folded value is also what the last
two cells must hold; it is deliberately not GCC's own run-time cell, which
on i686 keeps a `float` at the x87's precision across a cast (see
`expected_cells` in the script). Rows whose conversion is undefined (a
floating value outside the range of the integer type) are not generated:
the script converts on rationals to know.

`--check` runs four configurations: x86-64 and i686, at `-O2` with every row
and at `-O0` with the single casts.

| configuration | rows | at `dff6c0c` | now |
|---|---|---|---|
| x86-64 `-O2` | 24,031 | 4,749 differ; 2,800 more are in programs that crash the compiler | 0 |
| x86-64 `-O0`, every row | 24,031 | 3,066 differ; 6,000 more not compiled | 0 |
| i686 `-O2` | 13,921 | 494 differ; 12,400 more not compiled | 0 |
| i686 `-O0`, every row | 13,921 | 494 differ; 12,400 more not compiled | 0 |

It is a step of job `backend` and a gate of `scripts/ci_local.sh`.

## The thirteen defects

1. **A constant integer to a floating type** (`sema/const_eval.rs`). The
   integer was cut to the width of the target before it was converted, and
   the 32 bits a `float` was left with were read as unsigned.
   `integer_const_to_ctype` converts the whole integer by the signedness of
   its type, with one rounding.
2. **A chain of casts** (same file, and its twin in the lowering). After
   evaluating the operand, the evaluator walked it a second time to
   re-derive "the bits", truncating at each cast as if every cast were an
   integer of its size. The walk is gone from both evaluators: a constant is
   its value, and its own bits are the ones to convert.
3. **A floating type is matched by type**, not by size: `long double` has
   12 bytes on i686, and no arm for 12.
4. **A complex, decimal or vector target** got an integer carrier of its
   size. It is not folded by the analyzer now, which leaves it to the
   lowering.
5. **`(unsigned)x` of a floating constant above `INT_MAX`**
   (`common/const_eval.rs`, `f128_to_ctype`) came out in the 32-bit carrier,
   negative to whatever read it next. An `unsigned int` rides the 64-bit
   one, zero-extended, as every other producer has it.
6. **The usual arithmetic conversions of a floating operation**
   (`common/const_arith.rs`, `eval_const_binop_float`). Every integer
   operand was read as a signed `double`. Operands are brought to the common
   type now: `long double` if either is, else `double` if either is, else
   `float`; an integer by its signedness. Long doubles are compared, and
   tested for zero, in their own format.
7. **A 128-bit integer to binary128 and to long double**
   (`common/long_double.rs`). The low bits were cut off; and a long double
   was reached through binary128. `round_u128_to_precision` is the one
   rounding (on `round_shift_half_even`, the rule the file already has);
   `u128_to_long_double_bytes` rounds once at the precision the target's
   long double has.
8. **The optimizer's folds** (`passes/constant_fold.rs`). An integer reached
   `float` through `double`; a constant of a narrow unsigned type was
   widened to 128 bits from its carrier's 64-bit image (`U8` 255 is
   `I8(-1)`).
9. **A static initializer** (`ir/constants.rs`, `coerce_to_with_src`). An
   integer was widened to 128 bits by the target's signedness; a 128-bit
   integer was converted to a floating type from its low half; a long double
   reached `float` through its `double` shadow.
10. **The lowering's `(unsigned char)255.5`** was the IR-typed image
    `I8(-1)` where that evaluator's values are zero-extended.
11. **A const object's recorded value** (`sema/analysis.rs`, `fold_to_type`).
    A floating initializer of an `unsigned long` saturated at `LONG_MAX`; an
    `unsigned __int128` initializer of a floating object was read as signed.
12. **`__int128` to and from `long double` at run time**
    (`backend/x86/codegen/cast_ops.rs`). The shared cast path calls the `tf`
    routines, which are binary128's: right for AArch64 and RISC-V, where
    that is long double. On x86 the format is the x87's and the routines are
    `__floattixf`, `__floatuntixf` (result in `%st(0)`), `__fixxfti`,
    `__fixunsxfti` (argument in memory).
13. **`_Float128` from a narrow integer at run time** (`ir/lowering/lower.rs`,
    `convert_to_f128`). The operand was handed to `__floatsitf` or
    `__floatditf` as it was; it is widened to the routine's parameter by its
    own type.

## What is left

* **lccc's time at `-O0` grows faster than a function.** A generated
  function of 3,200 lines (400 rows in one `main`) compiled in 13.4 s at
  `-O0` and 4.5 s at `-O2`; GCC took 0.5 s and 2.1 s. The script keeps 25
  rows to a function for that reason. Not examined.
* **Decimal and complex targets** are not in the matrix. The analyzer no
  longer invents a value for them; whether the lowering's is right for every
  source is not measured.
* **`-mfpmath=sse` on i686** is refused by lccc, so the i686 half runs with
  the x87. The folded cells do not depend on it.
* **`-fexcess-precision=standard`**: lccc rounds at every cast and gives a
  constant the precision of its type, which is neither of GCC's two modes on
  i686 (`fast` keeps excess precision across a cast at run time, `standard`
  gives it to constants). The option is accepted with a warning and changes
  nothing.
