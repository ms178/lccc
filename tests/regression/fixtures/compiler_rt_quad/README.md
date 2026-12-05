# Freestanding binary128 test runtime

Unmodified LLVM compiler-rt sources from `llvmorg-23.1.7`, commit `6532c21545b74e8dbc62183785d397da73e2442e`.
Upstream: https://github.com/llvm/llvm-project/tree/6532c21545b74e8dbc62183785d397da73e2442e/compiler-rt/lib/builtins

Only the six C files and their private include closure needed by the alloca
and complex-construction witnesses are included. `LICENSE.TXT` is the
upstream compiler-rt license. These files are test support, not compiler
implementations or additional numerical features.

`check_alloca_builtins.py` compiles this runtime with the asserted Clang
23.1.7, not the candidate, for AArch64 and RISC-V. Both Clang and LCCC
witness objects link to the same runtime and execute under QEMU. Missing
helpers, compiler failures or nonzero exits fail the gate; no tested
long-double operation is skipped or replaced with a double approximation.
The generic upstream `fp_mode.c` supplies the freestanding default
round-to-nearest environment; this is not a nondefault-fenv test.

## Imported file SHA-256 identities

```text
1a8f1058753f1ba890de984e48f0242a3a5c29a6a8f2ed9fd813f36985387e8d  LICENSE.TXT
b23037fd20a30845a5c19414659ac2820de33a5ea4abf65c2aceaa8ba94fd102  addtf3.c
4656413b5b87c11855a053a55f1c1fb8c483c1b6c5183b5e70ba1ca6e939819d  comparetf2.c
ff89c13b098b55aed90473cde432df5b3009e867558c9fa9a6fd3789fc5b0e6d  fixunstfdi.c
24a32bf0ac8589d0c0c2fb68c01d94cb24d3e580648da7374013d82a08c6ceaa  floatunditf.c
d6fa6e3c97cdd0dde376e73711c7ec22a2e0b3aa6bbda310944eeb44fd0821ee  fp_add_impl.inc
e4693520d2eb36ff6af00ea405299cb1ba30b1375d6f2a5ab37911d9908d3366  fp_compare_impl.inc
fc0d0b1b6fd1b3ec61ed3cd96e634de9f380eb76b7161fea91ddbddece71ac09  fp_fixuint_impl.inc
cf3a5301c95986a9b392edba32dfe7ac27d3352d266e284e528a09413f84f6cc  fp_lib.h
0f626fefe2e19854549dfe598bd168a770bae7e1cab34b459871fabec4632f25  fp_mode.c
874aa9eee8990ae2a6f48127ddb48c3198a8fa741f634f93053ebac3f89e1e83  fp_mode.h
ec5175561075845b7b16a92ad5ecdfd42a284de2736dd07e4ca7011b75c37709  int_endianness.h
a5735bf1bfacecd6cf5785ed19ae62a981ff2f0923c38caa99f4af47f2be57b5  int_lib.h
ddc3abe104d4500630174d7e0c3190d203c968213eb189097f70aec55a33c352  int_math.h
198552b25faf8a75b077ea145591cd7f6762b7f2712321b18f5e38fee8cc2a1e  int_types.h
63d06198ab720a75c20bfd84be895c2746581b129168bae6201e7384bbb0473b  int_util.h
e68ff5c165411378b63779937f24ac7b7b9e15d76387187e3fd5e1673e946600  subtf3.c
```
