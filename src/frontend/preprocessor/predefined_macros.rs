//! Predefined macros and target configuration.
//!
//! Contains the predefined macro tables (standard C, platform, GCC compat,
//! type limits, float characteristics, etc.) and architecture-specific
//! setup for aarch64 and riscv64.

use std::path::PathBuf;

use super::macro_defs::{MacroDef, MacroTable};
use super::pipeline::Preprocessor;

/// Decide whether a default include path survives a switch to a non-x86
/// target when no target sysroot is installed.
///
/// GCC's private `<prefix>/lib/gcc/<triplet>/<version>/include` directory is
/// TARGET-NEUTRAL: it owns `stdbool.h`, `stdarg.h`, `stddef.h`, `float.h` and
/// `iso646.h`. Dropping every path containing "x86_64" (the old AArch64 and
/// RISC-V setup) made even a trivial translation unit fail without a cross
/// sysroot. Everything else that mentions x86_64 is ABI-specific and must go:
/// glibc multiarch directories encode `__WORDSIZE` / `__x86_64__` in
/// `bits/wordsize.h`, and GCC's `include-fixed` holds a `limits.h` wrapper
/// that pulls glibc headers which do not exist for the cross target.
///
/// Recognise the GCC-private directory by its SHAPE rather than by a
/// hard-coded `/usr/lib/gcc/x86_64-` prefix: the oracle toolchain may live in
/// a release-tag cache under `$HOME`, where the old predicate silently
/// dropped it again. Pure string predicate, so the whole decision matrix is
/// unit-testable without a filesystem or an installed cross toolchain.
pub(super) fn keeps_cross_target_include(path: &str) -> bool {
    if !path.contains("x86_64") {
        return true;
    }
    let normalized = path.trim_end_matches('/');
    normalized.contains("/gcc/") && normalized.ends_with("/include")
}

/// LCCC_SYSROOT-aware candidate mapping for built-in include discovery.
///
/// This legacy overlay is not GNU `--sysroot`: when `LCCC_SYSROOT` is set,
/// an existing prefixed candidate is preferred, but the original host path
/// remains a fallback. Only selected target-specific defaults use it. It can
/// help consume an unpacked multilib tree but does not isolate header search.
/// See the linker-side overlay in `backend/common.rs` for CRT/library lookup.
fn sysroot_candidate(path: &str) -> PathBuf {
    if let Ok(root) = std::env::var("LCCC_SYSROOT") {
        if !root.is_empty() {
            let prefixed = format!("{}{}", root.trim_end_matches('/'), path);
            if PathBuf::from(&prefixed).is_dir() {
                return PathBuf::from(prefixed);
            }
        }
    }
    PathBuf::from(path)
}

/// Object-like predefined macros, grouped by category; the order matches
/// GCC's own predefined-macro output so a `-dM -E` diff reads cleanly.
const PREDEFINED_OBJECT_MACROS: &[(&str, &str)] = &[
    // Standard C
    ("__STDC__", "1"),
    ("__STDC_VERSION__", "202311L"), // C23, GCC 16.2 default dialect
    ("__STDC_HOSTED__", "1"),
    // C23 #embed result constants (N3018). Defined unconditionally,
    // matching lccc's permissive-extension dialect policy (#embed is
    // accepted in every -std= mode, like GNU default modes accept
    // newer-dialect features as extensions).
    ("__STDC_EMBED_NOT_FOUND__", "0"),
    ("__STDC_EMBED_FOUND__", "1"),
    ("__STDC_EMBED_EMPTY__", "2"),
    // Platform
    ("__linux__", "1"),
    ("__linux", "1"),
    ("linux", "1"),
    ("__gnu_linux__", "1"),
    ("__unix__", "1"),
    ("__unix", "1"),
    ("unix", "1"),
    ("__LP64__", "1"),
    ("_LP64", "1"),
    // Default arch: x86_64 (overridden by set_target)
    ("__x86_64__", "1"),
    ("__x86_64", "1"),
    ("__amd64__", "1"),
    ("__amd64", "1"),
    // GCC compatibility claim. The compiler targets **GCC 16.2** semantics
    // (see docs/GCC16-PARITY-ASSESSMENT-2026-10-27.md), so it claims 16.2:
    // a claim lower than the implemented language level makes headers take
    // the pre-16 code paths (`__GNUC_PREREQ`), while a claim higher than the
    // implementation would be an over-claim. Keep this in lockstep with
    // `-dumpversion`/`-dumpfullversion` (src/driver/cli.rs) and with the
    // `GCC_VERSION_*` constants below; `tests/regression/check_macro_parity.sh`
    // fails if they diverge.
    ("__GNUC__", "16"),
    ("__GNUC_MINOR__", "2"),
    ("__GNUC_PATCHLEVEL__", "0"),
    ("__VERSION__", "\"16.2.0\""),
    // C99 inline semantics: tells gnulib and other libraries that
    // plain `inline` provides an inline definition only (no external symbol).
    ("__GNUC_STDC_INLINE__", "1"),
    // --- GCC 16.2 predefined environment (measured 2026-10-27) -------
    // Spellings and values are byte-identical to `gcc-16 -dM -E` on
    // x86-64 so the macro-parity gate diffs to zero on these rows.
    // `__BIGGEST_ALIGNMENT__` is NOT here: it is target-dependent, see
    // `define_predefined_macros`.
    ("__CHAR8_TYPE__", "unsigned char"),
    ("__FINITE_MATH_ONLY__", "0"),
    ("__FLOAT_WORD_ORDER__", "__ORDER_LITTLE_ENDIAN__"),
    ("__SIZEOF_FLOAT80__", "16"),
    ("__GXX_ABI_VERSION", "1021"),
    ("__REGISTER_PREFIX__", ""),
    ("__SIG_ATOMIC_TYPE__", "int"),
    ("__GCC_HAVE_DWARF2_CFI_ASM", "1"),
    // GCC defines this on every target that implements `=@cc<cond>` flag
    // output operands, which is how headers decide whether they may use them:
    // the Linux kernel's `CC_SET`/`CC_OUT` expand to a flag output only when
    // it is defined, and a compiler that omits the macro silently gets the
    // flags-clobbering fallback instead. lccc implements flag outputs on
    // x86-64, i686 and AArch64, so it claims them on exactly those targets;
    // `set_target` undefines the macro again for RISC-V, whose back end has no
    // condition register (GCC does not define it there either).
    ("__GCC_ASM_FLAG_OUTPUTS__", "1"),
    ("__GCC_HAVE_SYNC_COMPARE_AND_SWAP_1", "1"),
    ("__GCC_HAVE_SYNC_COMPARE_AND_SWAP_2", "1"),
    ("__GCC_HAVE_SYNC_COMPARE_AND_SWAP_4", "1"),
    ("__GCC_HAVE_SYNC_COMPARE_AND_SWAP_8", "1"),
    ("__GCC_ATOMIC_TEST_AND_SET_TRUEVAL", "1"),
    ("__GCC_ATOMIC_BOOL_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_CHAR_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_CHAR8_T_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_CHAR16_T_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_CHAR32_T_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_SHORT_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_INT_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_LONG_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_LLONG_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_WCHAR_T_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_POINTER_LOCK_FREE", "2"),
    ("__STDC_IEC_559__", "1"),
    ("__STDC_IEC_559_COMPLEX__", "1"),
    ("__STDC_IEC_60559_BFP__", "201404L"),
    ("__STDC_IEC_60559_COMPLEX__", "201404L"),
    ("__STDC_ISO_10646__", "201706L"),
    ("__FLT_IS_IEC_60559__", "1"),
    ("__DBL_IS_IEC_60559__", "1"),
    ("__LDBL_IS_IEC_60559__", "1"),
    (
        "__FLT_NORM_MAX__",
        "3.40282346638528859811704183484516925e+38F",
    ),
    (
        "__DBL_NORM_MAX__",
        "((double)1.79769313486231570814527423731704357e+308L)",
    ),
    (
        "__LDBL_NORM_MAX__",
        "1.18973149535723176502126385303097021e+4932L",
    ),
    ("__INT8_MAX__", "0x7f"),
    ("__INT16_MAX__", "0x7fff"),
    ("__INT32_MAX__", "0x7fffffff"),
    ("__INT64_MAX__", "0x7fffffffffffffffL"),
    ("__INTMAX_MAX__", "0x7fffffffffffffffL"),
    ("__INTPTR_MAX__", "0x7fffffffffffffffL"),
    ("__UINT8_MAX__", "0xff"),
    ("__UINT16_MAX__", "0xffff"),
    ("__UINT32_MAX__", "0xffffffffU"),
    ("__UINT64_MAX__", "0xffffffffffffffffUL"),
    ("__UINTMAX_MAX__", "0xffffffffffffffffUL"),
    ("__UINTPTR_MAX__", "0xffffffffffffffffUL"),
    ("__INT_LEAST8_MAX__", "0x7f"),
    ("__INT_LEAST16_MAX__", "0x7fff"),
    ("__INT_LEAST32_MAX__", "0x7fffffff"),
    ("__INT_LEAST64_MAX__", "0x7fffffffffffffffL"),
    ("__UINT_LEAST8_MAX__", "0xff"),
    ("__UINT_LEAST16_MAX__", "0xffff"),
    ("__UINT_LEAST32_MAX__", "0xffffffffU"),
    ("__UINT_LEAST64_MAX__", "0xffffffffffffffffUL"),
    ("__INT_FAST8_MAX__", "0x7f"),
    ("__INT_FAST16_MAX__", "0x7fffffffffffffffL"),
    ("__INT_FAST32_MAX__", "0x7fffffffffffffffL"),
    ("__INT_FAST64_MAX__", "0x7fffffffffffffffL"),
    ("__UINT_FAST8_MAX__", "0xff"),
    ("__UINT_FAST16_MAX__", "0xffffffffffffffffUL"),
    ("__UINT_FAST32_MAX__", "0xffffffffffffffffUL"),
    ("__UINT_FAST64_MAX__", "0xffffffffffffffffUL"),
    // sizeof macros
    ("__SIZEOF_POINTER__", "8"),
    ("__SIZEOF_INT__", "4"),
    ("__SIZEOF_LONG__", "8"),
    ("__SIZEOF_LONG_LONG__", "8"),
    ("__SIZEOF_SHORT__", "2"),
    ("__SIZEOF_FLOAT__", "4"),
    ("__SIZEOF_DOUBLE__", "8"),
    ("__SIZEOF_SIZE_T__", "8"),
    ("__SIZEOF_PTRDIFF_T__", "8"),
    ("__SIZEOF_INT128__", "16"),
    ("__SIZEOF_WINT_T__", "4"),
    // Byte order
    ("__BYTE_ORDER__", "__ORDER_LITTLE_ENDIAN__"),
    ("__ORDER_LITTLE_ENDIAN__", "1234"),
    ("__ORDER_BIG_ENDIAN__", "4321"),
    // Type limits
    ("__CHAR_BIT__", "8"),
    ("__INT_MAX__", "2147483647"),
    ("__LONG_MAX__", "9223372036854775807L"),
    ("__LONG_LONG_MAX__", "9223372036854775807LL"),
    ("__SCHAR_MAX__", "127"),
    ("__SHRT_MAX__", "32767"),
    ("__SIZE_MAX__", "18446744073709551615UL"),
    ("__PTRDIFF_MAX__", "9223372036854775807L"),
    ("__WINT_MAX__", "4294967295U"),
    ("__WINT_MIN__", "0U"),
    ("__SIG_ATOMIC_MAX__", "2147483647"),
    ("__SIG_ATOMIC_MIN__", "(-2147483647-1)"),
    // Type names
    ("__SIZE_TYPE__", "long unsigned int"),
    ("__PTRDIFF_TYPE__", "long int"),
    ("__WINT_TYPE__", "unsigned int"),
    ("__CHAR16_TYPE__", "short unsigned int"),
    ("__CHAR32_TYPE__", "unsigned int"),
    ("__INTMAX_TYPE__", "long int"),
    ("__UINTMAX_TYPE__", "long unsigned int"),
    ("__INT8_TYPE__", "signed char"),
    ("__INT16_TYPE__", "short int"),
    ("__INT32_TYPE__", "int"),
    ("__INT64_TYPE__", "long int"),
    ("__UINT8_TYPE__", "unsigned char"),
    ("__UINT16_TYPE__", "short unsigned int"),
    ("__UINT32_TYPE__", "unsigned int"),
    ("__UINT64_TYPE__", "long unsigned int"),
    ("__INTPTR_TYPE__", "long int"),
    ("__UINTPTR_TYPE__", "long unsigned int"),
    ("__INT_LEAST8_TYPE__", "signed char"),
    ("__INT_LEAST16_TYPE__", "short int"),
    ("__INT_LEAST32_TYPE__", "int"),
    ("__INT_LEAST64_TYPE__", "long int"),
    ("__UINT_LEAST8_TYPE__", "unsigned char"),
    ("__UINT_LEAST16_TYPE__", "short unsigned int"),
    ("__UINT_LEAST32_TYPE__", "unsigned int"),
    ("__UINT_LEAST64_TYPE__", "long unsigned int"),
    ("__INT_FAST8_TYPE__", "signed char"),
    ("__INT_FAST16_TYPE__", "long int"),
    ("__INT_FAST32_TYPE__", "long int"),
    ("__INT_FAST64_TYPE__", "long int"),
    ("__UINT_FAST8_TYPE__", "unsigned char"),
    ("__UINT_FAST16_TYPE__", "long unsigned int"),
    ("__UINT_FAST32_TYPE__", "long unsigned int"),
    ("__UINT_FAST64_TYPE__", "long unsigned int"),
    // FLT characteristics
    ("__FLT_MANT_DIG__", "24"),
    ("__FLT_DIG__", "6"),
    ("__FLT_MIN_EXP__", "(-125)"),
    ("__FLT_MIN_10_EXP__", "(-37)"),
    ("__FLT_MAX_EXP__", "128"),
    ("__FLT_MAX_10_EXP__", "38"),
    ("__FLT_MAX__", "3.40282346638528859811704183484516925e+38F"),
    ("__FLT_MIN__", "1.17549435082228750796873653722224568e-38F"),
    (
        "__FLT_EPSILON__",
        "1.19209289550781250000000000000000000e-7F",
    ),
    ("__FLT_RADIX__", "2"),
    // IR operations use their declared FP precision. In particular,
    // i686's x87 cache must round through F64 before forwarding.
    // GCC's real <float.h> expands FLT_EVAL_METHOD to these names.
    ("__FLT_EVAL_METHOD__", "0"),
    ("__FLT_EVAL_METHOD_TS_18661_3__", "0"),
    (
        "__FLT_DENORM_MIN__",
        "1.40129846432481707092372958328991613e-45F",
    ),
    // DBL characteristics
    ("__DBL_MANT_DIG__", "53"),
    ("__DBL_DIG__", "15"),
    ("__DBL_MIN_EXP__", "(-1021)"),
    ("__DBL_MIN_10_EXP__", "(-307)"),
    ("__DBL_MAX_EXP__", "1024"),
    ("__DBL_MAX_10_EXP__", "308"),
    ("__DBL_MAX__", "1.79769313486231570814527423731704357e+308"),
    ("__DBL_MIN__", "2.22507385850720138309023271733240406e-308"),
    (
        "__DBL_EPSILON__",
        "2.22044604925031308084726333618164062e-16",
    ),
    (
        "__DBL_DENORM_MIN__",
        "4.94065645841246544176568792868221372e-324",
    ),
    // LDBL characteristics
    ("__LDBL_MANT_DIG__", "64"),
    ("__LDBL_DIG__", "18"),
    ("__LDBL_MIN_EXP__", "(-16381)"),
    ("__LDBL_MIN_10_EXP__", "(-4931)"),
    ("__LDBL_MAX_EXP__", "16384"),
    ("__LDBL_MAX_10_EXP__", "4932"),
    (
        "__LDBL_MAX__",
        "1.18973149535723176502126385303097021e+4932L",
    ),
    (
        "__LDBL_MIN__",
        "3.36210314311209350626267781732175260e-4932L",
    ),
    (
        "__LDBL_EPSILON__",
        "1.08420217248550443400745280086994171e-19L",
    ),
    (
        "__LDBL_DENORM_MIN__",
        "3.64519953188247460252840593361941982e-4951L",
    ),
    ("__SIZEOF_LONG_DOUBLE__", "16"),
    // Float feature flags
    ("__FLT_HAS_INFINITY__", "1"),
    ("__FLT_HAS_QUIET_NAN__", "1"),
    ("__FLT_HAS_DENORM__", "1"),
    ("__DBL_HAS_INFINITY__", "1"),
    ("__DBL_HAS_QUIET_NAN__", "1"),
    ("__DBL_HAS_DENORM__", "1"),
    ("__LDBL_HAS_INFINITY__", "1"),
    ("__LDBL_HAS_QUIET_NAN__", "1"),
    ("__LDBL_HAS_DENORM__", "1"),
    ("__FLT_DECIMAL_DIG__", "9"),
    ("__DBL_DECIMAL_DIG__", "17"),
    ("__LDBL_DECIMAL_DIG__", "21"),
    ("__DECIMAL_DIG__", "21"),
    // _Float128 characteristics (IEEE binary128; GCC-compatible values).
    // glibc's float128_private.h keys off __FLT128_MANT_DIG__ etc.
    ("__SIZEOF_FLOAT128__", "16"),
    ("__FLT128_MANT_DIG__", "113"),
    ("__FLT128_DIG__", "33"),
    ("__FLT128_MIN_EXP__", "(-16381)"),
    ("__FLT128_MIN_10_EXP__", "(-4931)"),
    ("__FLT128_MAX_EXP__", "16384"),
    ("__FLT128_MAX_10_EXP__", "4932"),
    ("__FLT128_DECIMAL_DIG__", "36"),
    (
        "__FLT128_MAX__",
        "1.18973149535723176508575932662800702e+4932F128",
    ),
    (
        "__FLT128_NORM_MAX__",
        "1.18973149535723176508575932662800702e+4932F128",
    ),
    (
        "__FLT128_EPSILON__",
        "1.92592994438723585305597794258492732e-34F128",
    ),
    (
        "__FLT128_MIN__",
        "3.36210314311209350626267781732175260e-4932F128",
    ),
    (
        "__FLT128_DENORM_MIN__",
        "6.47517511943802511092443895822764655e-4966F128",
    ),
    (
        "__FLT128_TRUE_MIN__",
        "6.47517511943802511092443895822764655e-4966F128",
    ),
    ("__FLT128_HAS_INFINITY__", "1"),
    ("__FLT128_HAS_QUIET_NAN__", "1"),
    ("__FLT128_HAS_DENORM__", "1"),
    // ISO C23 _Float16 & GCC/Clang __bf16 characteristics (exact GCC 16.2 values).
    ("__FLT16_MANT_DIG__", "11"),
    ("__FLT16_DIG__", "3"),
    ("__FLT16_MIN_EXP__", "(-13)"),
    ("__FLT16_MIN_10_EXP__", "(-4)"),
    ("__FLT16_MAX_EXP__", "16"),
    ("__FLT16_MAX_10_EXP__", "4"),
    ("__FLT16_DECIMAL_DIG__", "5"),
    (
        "__FLT16_MAX__",
        "6.55040000000000000000000000000000000e+4F16",
    ),
    (
        "__FLT16_NORM_MAX__",
        "6.55040000000000000000000000000000000e+4F16",
    ),
    (
        "__FLT16_EPSILON__",
        "9.76562500000000000000000000000000000e-4F16",
    ),
    (
        "__FLT16_MIN__",
        "6.10351562500000000000000000000000000e-5F16",
    ),
    (
        "__FLT16_DENORM_MIN__",
        "5.96046447753906250000000000000000000e-8F16",
    ),
    ("__FLT16_HAS_INFINITY__", "1"),
    ("__FLT16_HAS_QUIET_NAN__", "1"),
    ("__FLT16_HAS_DENORM__", "1"),
    ("__FLT16_IS_IEC_60559__", "1"),
    ("__BFLT16_MANT_DIG__", "8"),
    ("__BFLT16_DIG__", "2"),
    ("__BFLT16_MIN_EXP__", "(-125)"),
    ("__BFLT16_MIN_10_EXP__", "(-37)"),
    ("__BFLT16_MAX_EXP__", "128"),
    ("__BFLT16_MAX_10_EXP__", "38"),
    ("__BFLT16_DECIMAL_DIG__", "4"),
    (
        "__BFLT16_MAX__",
        "3.38953138925153547590470800371487867e+38BF16",
    ),
    (
        "__BFLT16_NORM_MAX__",
        "3.38953138925153547590470800371487867e+38BF16",
    ),
    (
        "__BFLT16_EPSILON__",
        "7.81250000000000000000000000000000000e-3BF16",
    ),
    (
        "__BFLT16_MIN__",
        "1.17549435082228750796873653722224568e-38BF16",
    ),
    (
        "__BFLT16_DENORM_MIN__",
        "9.18354961579912115600575419704879436e-41BF16",
    ),
    ("__BFLT16_HAS_INFINITY__", "1"),
    ("__BFLT16_HAS_QUIET_NAN__", "1"),
    ("__BFLT16_HAS_DENORM__", "1"),
    ("__BFLT16_IS_IEC_60559__", "0"),
    // C23 decimal floating point (_Decimal32/64/128, IEEE 754-2008
    // BID). GCC defines the __DEC*_*__ family and __STDC_DEC_FP__
    // whenever DFP is enabled.
    ("__SIZEOF_DECIMAL32__", "4"),
    ("__SIZEOF_DECIMAL64__", "8"),
    ("__SIZEOF_DECIMAL128__", "16"),
    ("__DEC32_MANT_DIG__", "7"),
    ("__DEC32_MIN_EXP__", "(-94)"),
    ("__DEC32_MAX_EXP__", "97"),
    ("__DEC32_DIG__", "7"),
    ("__DEC32_MIN__", "1e-95DF"),
    ("__DEC32_MAX__", "9.999999e96DF"),
    ("__DEC32_EPSILON__", "1e-6DF"),
    ("__DEC32_SUBNORMAL_MIN__", "0.000001e-95DF"),
    ("__DEC64_MANT_DIG__", "16"),
    ("__DEC64_MIN_EXP__", "(-382)"),
    ("__DEC64_MAX_EXP__", "385"),
    ("__DEC64_DIG__", "16"),
    ("__DEC64_MIN__", "1e-383DD"),
    ("__DEC64_MAX__", "9.999999999999999e384DD"),
    ("__DEC64_EPSILON__", "1e-15DD"),
    ("__DEC64_SUBNORMAL_MIN__", "0.000000000000001e-383DD"),
    ("__DEC128_MANT_DIG__", "34"),
    ("__DEC128_MIN_EXP__", "(-6142)"),
    ("__DEC128_MAX_EXP__", "6145"),
    ("__DEC128_DIG__", "34"),
    ("__DEC128_MIN__", "1e-6143DL"),
    (
        "__DEC128_MAX__",
        "9.999999999999999999999999999999999e6144DL",
    ),
    ("__DEC128_EPSILON__", "1e-33DL"),
    (
        "__DEC128_SUBNORMAL_MIN__",
        "0.000000000000000000000000000000001e-6143DL",
    ),
    ("__DEC_EVAL_METHOD__", "2"),
    ("__DECIMAL_BID_FORMAT__", "1"),
    ("__STDC_DEC_FP__", "200704L"),
    ("__STDC_IEC_60559_TYPES_EXT__", "202311L"),
    // GCC extensions
    ("__GNUC_VA_LIST", "1"),
    ("__extension__", ""),
    // NOTE: GNU keyword aliases (__inline__, __volatile__, __asm__, __const__,
    // __restrict__, __signed__, __typeof__) are handled as keyword tokens in
    // the lexer (token.rs), not as macros, because GCC treats them as reserved
    // keywords immune to #define redefinition.
    // __alignof/__alignof__ are handled as keyword tokens (GnuAlignof)
    // in the lexer, not as macros - they return preferred alignment,
    // which differs from C11 _Alignof on i686.
    // Named address spaces (Linux kernel): __seg_gs/__seg_fs are handled
    // as keyword tokens in the lexer (token.rs), not as macros.
    // _Float128 / __float128 are REAL builtin types (lexer keyword
    // TokenKind::Float128, IEEE binary128, soft-float arithmetic via the
    // libgcc __addtf3 family) — NOT macros. Defining them as macros
    // would shadow the keyword and silently convert to 80-bit long
    // double. _Float32/_Float64/_Float32x/_Float64x share the formats
    // of standard types on x86-64, so they map via macros (GCC-compatible).
    ("_Float32", "float"),
    ("_Float64", "double"),
    ("_Float32x", "double"),
    ("_Float64x", "long double"),
    // MSVC integer type specifiers
    ("__int8", "char"),
    ("__int16", "short"),
    ("__int32", "int"),
    ("__int64", "long long"),
    // ELF ABI
    ("__USER_LABEL_PREFIX__", ""),
    // GNU C attribute macros (strip)
    ("__LEAF", ""),
    ("__LEAF_ATTR", ""),
    ("__wur", ""),
    // Date/time: __DATE__ and __TIME__ are defined dynamically below
    // so they reflect either SOURCE_DATE_EPOCH or the current compile time.
    // GCC atomic lock-free macros
    ("__GCC_ATOMIC_BOOL_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_CHAR_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_CHAR16_T_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_CHAR32_T_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_WCHAR_T_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_SHORT_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_INT_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_LONG_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_LLONG_LOCK_FREE", "2"),
    ("__GCC_ATOMIC_POINTER_LOCK_FREE", "2"),
    // ELF
    ("__ELF__", "1"),
    // Note: __PIC__/__pic__ are conditionally defined via set_pic(),
    // not here, so they are only present when -fPIC is active.
    // __CET__ is NOT predefined here: GCC only defines it under an
    // active -fcf-protection (see set_cet(), called from the driver
    // with the parsed flag). Predefining it unconditionally broke
    // glibc --disable-cet (undefined _dl_cet_* at the ld.so link).
    // SSE/MMX feature macros: SSE2 is baseline for x86_64.
    // Removed for non-x86_64 targets in set_target().
    // Many projects (dr_libs, minimp3, stb_image, etc.) use #ifdef __SSE2__
    // to enable SIMD code paths.
    ("__SSE__", "1"),
    ("__SSE2__", "1"),
    ("__MMX__", "1"),
    ("__SSE_MATH__", "1"),
    ("__SSE2_MATH__", "1"),
    // Pragma support flags
    ("__PRAGMA_REDEFINE_EXTNAME", "1"),
];

/// Function-like predefined macros: (name, params, body).
const PREDEFINED_FUNC_MACROS: &[(&str, &[&str], &str)] = &[
    (
        "__builtin_offsetof",
        &["type", "member"],
        // The cast type is `OFFSETOF_SIZE_TYPEDEF` (common/types.rs).
        "((__lccc_offsetof_size_t)&((type *)0)->member)",
    ),
    // Integer-constant construction macros. GCC predefines these (they
    // are how <stdint.h> implements INT64_C without knowing the target's
    // type spelling); measured byte-identical to `gcc-16 -dM -E`.
    ("__INT8_C", &["c"], "c"),
    ("__INT16_C", &["c"], "c"),
    ("__INT32_C", &["c"], "c"),
    ("__INT64_C", &["c"], "c ## L"),
    ("__INTMAX_C", &["c"], "c ## L"),
    ("__UINT8_C", &["c"], "c"),
    ("__UINT16_C", &["c"], "c"),
    ("__UINT32_C", &["c"], "c ## U"),
    ("__UINT64_C", &["c"], "c ## UL"),
    ("__UINTMAX_C", &["c"], "c ## UL"),
    // __has_builtin, __has_attribute, __has_feature, __has_extension,
    // __has_include, and __has_include_next are NOT defined as macros.
    // They are handled as special preprocessor operators:
    // - #ifdef checks use is_defined() which special-cases them
    // - #if evaluation uses resolve_defined_in_expr() in expr_eval.rs
];

/// The real-valued Annex F / IEEE-754 claim: the two macros GCC 16.2 removes
/// when the claim is withdrawn.
///
/// Values are copied from `gcc-16 -dM -E` byte for byte. The `__GCC_IEC_559*`
/// pair is not in either table because it is not removed when withdrawn — GCC
/// redefines it to 0 — so it needs a different value per state.
const IEC_559_CLAIM_MACROS: &[(&str, &str)] = &[
    ("__STDC_IEC_559__", "1"),
    ("__STDC_IEC_60559_BFP__", "201404L"),
];

/// The *complex* claim, which `-fcx-limited-range` withdraws on its own (GCC
/// 16.2 keeps `__STDC_IEC_559__` 1 but drops `__STDC_IEC_559_COMPLEX__`).
const IEC_559_COMPLEX_CLAIM_MACROS: &[(&str, &str)] = &[
    ("__STDC_IEC_559_COMPLEX__", "1"),
    ("__STDC_IEC_60559_COMPLEX__", "201404L"),
];

/// The source-visible fast-math sub-option macros the driver derives.
///
/// A plain POD of `bool`s: it is built once per translation unit from driver
/// state and consumed by [`Preprocessor::set_fast_math_sub_macros`], so the
/// whole group is always installed together and the compiler can never publish
/// a half-updated macro set.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FastMathSubMacros {
    /// `__NO_SIGNED_ZEROS__`: the sign of a zero result is not significant.
    pub no_signed_zeros: bool,
    /// `__NO_TRAPPING_MATH__`: floating-point traps are not observable.
    pub no_trapping_math: bool,
    /// `__RECIPROCAL_MATH__`: `x / y` may become `x * (1 / y)`.
    pub reciprocal_math: bool,
    /// `__ASSOCIATIVE_MATH__`: `-funsafe-math-optimizations` is in force
    /// (GCC 16.2 keys this on the unsafe-math flag, not on reassociation).
    pub associative_math: bool,
    /// `__ROUNDING_MATH__`: the dynamic rounding mode is observable.
    pub rounding_math: bool,
    /// The Annex F / IEEE-754 conformance claim still holds for real arithmetic.
    pub iec_559: bool,
    /// The same claim still holds for complex arithmetic. `-fcx-limited-range`
    /// withdraws this one on its own, so it is a separate term rather than a
    /// copy of `iec_559`.
    pub iec_559_complex: bool,
}

impl Preprocessor {
    /// Define standard predefined macros.
    ///
    /// Object-like macros are defined via a static table to keep this compact.
    /// Function-like macros (with parameters) are defined individually below.
    pub(super) fn define_predefined_macros(&mut self) {
        // The tables are module-level constants: the function is the
        // sequencing (table, then `-fshort-wchar` overrides, then date/time,
        // then the function-like set), not the data.
        for &(name, body) in PREDEFINED_OBJECT_MACROS {
            self.define_simple_macro(name, body);
        }

        // `wchar_t`'s five macros depend on the target (signed on x86 and
        // RISC-V, unsigned on AArch64) and on `-fshort-wchar`, which rewrites
        // exactly these five and nothing else (`__WINT_*` stay 32-bit,
        // verified against GCC's `-dM -E` output for both flag settings). They
        // come from the functions behind `wchar_ctype()`, so the macros, the
        // type and the value of `L'x'` give one answer.
        {
            use crate::common::types as ty;
            for (name, body) in [
                ("__SIZEOF_WCHAR_T__", ty::wchar_sizeof()),
                ("__WCHAR_MAX__", ty::wchar_max()),
                ("__WCHAR_MIN__", ty::wchar_min()),
                ("__WCHAR_WIDTH__", ty::wchar_width()),
                ("__WCHAR_TYPE__", ty::wchar_type_spelling()),
            ] {
                self.define_simple_macro(name, body);
            }
        }

        // GCC's `__BIGGEST_ALIGNMENT__` is `BIGGEST_ALIGNMENT` — the *same*
        // number that caps C11 `_Alignof` for non-user-aligned types
        // (`min_align_of_type`). It therefore has to come from the target
        // model at run time, not from the table above: on x86 GCC widens it
        // with the requested ISA (16 baseline, 32 under `-mavx`, 64 under
        // `-mavx512f`, -m32 included), exactly the value `Driver::run`
        // publishes to `set_target_biggest_alignment` before the
        // preprocessor is built. A pinned 16 — which this file and
        // `builtin_macros::EXTRA_GCC_PREDEFINES` both carried — under-aligns
        // every `__BIGGEST_ALIGNMENT__`-sized buffer as soon as a 32/64-byte
        // object exists (an `__m256`/`__m512` spill, a `vector_size(32|64)`
        // local), while `_Alignof` in the same TU already reports 32/64:
        // a self-inconsistent translation unit. Measured GCC 16.2: 16/32/64
        // for default/`-mavx`/`-mavx512f`; 32 under `-mno-sse2 -mavx2` and
        // `-mno-sse -mavx` (the ISA request decides, not the SSE denials);
        // back to 16 after `-mno-avx512f`. Clang 23.1.4 pins 16 and is
        // internally inconsistent (`_Alignof(v64)` is 64 there), so GCC is
        // the only coherent oracle.
        // `to_string()` is the right spelling by construction: GCC's macro is
        // a plain decimal integer object-like macro, with no suffix and no
        // parentheses, and `set_target_biggest_alignment` has already
        // asserted the value is a power of two. One small allocation per
        // translation unit, against the per-token traffic of a preprocessor
        // run.
        let biggest_alignment = crate::common::types::target_biggest_alignment();
        self.define_simple_macro("__BIGGEST_ALIGNMENT__", &biggest_alignment.to_string());

        // `__DATE__` and `__TIME__` are *not* materialised here. They are the
        // only predefined macros whose value can be a diagnostic (a malformed
        // `SOURCE_DATE_EPOCH`), and they are sampled once per translation unit
        // anyway, so the macro table produces them on first use -- see
        // `MacroTable::push_date_time`. That keeps a build that never names them
        // from paying for a clock read, and lets the diagnostic point at the
        // token that asked rather than at start-up.

        // Note: __builtin_expect is handled as a real builtin (not a macro)
        // to properly evaluate side effects in the second argument.
        for &(name, params, body) in PREDEFINED_FUNC_MACROS {
            self.macros.define(MacroDef {
                paste_origins: Default::default(),
                name: name.to_string(),
                is_function_like: true,
                params: params.iter().map(|s| s.to_string()).collect(),
                is_variadic: false,
                has_named_variadic: false,
                body: body.to_string(),
            });
        }
    }

    /// `-fopenmp` / `-fno-openmp`: define or remove `_OPENMP`.
    ///
    /// The value 202111 is measured from `gcc-16 (GCC) 16.2.0 -fopenmp -dM -E`
    /// on this host.  LCCC implements the SINGLE-THREAD SERIAL OpenMP
    /// execution model: all `#pragma omp` directives are no-ops, which is a
    /// conforming OpenMP execution (one team of one thread).  Programs that
    /// actually call `omp_get_*` or `GOMP_*` fail at link time rather than
    /// silently receiving a fabricated runtime answer.
    pub fn set_openmp(&mut self, enabled: bool) {
        if enabled {
            self.define_simple_macro("_OPENMP", "202111");
        } else {
            self.macros.undefine("_OPENMP");
        }
    }

    /// Helper to define a simple object-like macro.
    pub(super) fn define_simple_macro(&mut self, name: &str, body: &str) {
        self.macros.define(MacroDef {
            paste_origins: Default::default(),
            name: name.to_string(),
            is_function_like: false,
            params: Vec::new(),
            is_variadic: false,
            has_named_variadic: false,
            body: body.to_string(),
        });
    }

    /// Redefine one of the function-like predefined macros for a target whose
    /// integer model differs from the x86-64 table above.
    pub(super) fn define_function_macro(&mut self, name: &str, params: &[&str], body: &str) {
        self.macros.define(MacroDef {
            paste_origins: Default::default(),
            name: name.to_string(),
            is_function_like: true,
            params: params.iter().map(|p| p.to_string()).collect(),
            is_variadic: false,
            has_named_variadic: false,
            body: body.to_string(),
        });
    }

    /// Locate the bundled `include/` directory shipped alongside the binary.
    ///
    /// Walks up to 5 parent directories from the canonicalized executable path
    /// looking for an `include/` directory that contains `emmintrin.h`.
    /// Falls back to the compile-time `CARGO_MANIFEST_DIR/include` path.
    /// Returns `Some(path)` when a valid bundled include directory is found.
    pub fn bundled_include_dir() -> Option<PathBuf> {
        // Try to find the include dir relative to the running binary.
        if let Ok(exe) = std::env::current_exe() {
            if let Ok(canonical) = exe.canonicalize() {
                let mut dir = canonical.as_path().parent();
                for _ in 0..5 {
                    if let Some(d) = dir {
                        let candidate = d.join("include");
                        if candidate.join("emmintrin.h").is_file() {
                            return Some(candidate);
                        }
                        dir = d.parent();
                    } else {
                        break;
                    }
                }
            }
        }

        // Standard system package fallback on Arch/CachyOS
        let pkg_fallback = PathBuf::from("/usr/lib/lccc/include");
        if pkg_fallback.join("emmintrin.h").is_file() {
            return Some(pkg_fallback);
        }

        // Compile-time fallback: CARGO_MANIFEST_DIR/include
        let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("include");
        if fallback.join("emmintrin.h").is_file() {
            return Some(fallback);
        }

        None
    }

    /// Get default system include paths (arch-neutral only).
    pub(super) fn default_system_include_paths() -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(8);
        // Bundled include directory takes priority over system GCC headers
        if let Some(bundled) = Self::bundled_include_dir() {
            paths.push(bundled);
        }

        // Dynamically find GCC include directories (highly robust and future-proof)
        for gcc_target in &[
            "x86_64-pc-linux-gnu",
            "x86_64-linux-gnu",
            "x86_64-redhat-linux",
            "i686-linux-gnu",
            "i686-redhat-linux",
            "aarch64-linux-gnu",
            "riscv64-linux-gnu",
        ] {
            let gcc_dir = format!("/usr/lib/gcc/{}", gcc_target);
            if let Ok(entries) = std::fs::read_dir(&gcc_dir) {
                for entry in entries.flatten() {
                    let candidate = entry.path().join("include");
                    if candidate.is_dir() {
                        paths.push(candidate);
                    }
                }
            }
        }

        // Only include arch-neutral paths here; arch-specific paths are added by set_target
        let candidates = [
            "/usr/local/include",
            "/usr/include/x86_64-pc-linux-gnu",
            "/usr/include/x86_64-linux-gnu",
            "/usr/include",
        ];
        for candidate in &candidates {
            let path = PathBuf::from(candidate);
            if path.is_dir() {
                paths.push(path);
            }
        }
        paths
    }

    /// Define `__STRICT_ANSI__` for strict ISO C modes (`-std=c99`, `-std=c11`, etc.).
    /// GCC defines this macro when `-std=cXX` (non-GNU) modes are used, and many
    /// headers (glibc's `<features.h>`, CPython's `pymacro.h`) check for it to
    /// gate GNU extensions like `typeof`.
    pub fn set_strict_ansi(&mut self, strict: bool) {
        if strict {
            self.define_simple_macro("__STRICT_ANSI__", "1");
        } else {
            self.macros.undefine("__STRICT_ANSI__");
        }
    }

    /// Set inline semantics mode: GNU89 vs C99.
    /// When `gnu89` is true, defines `__GNUC_GNU_INLINE__` and undefines `__GNUC_STDC_INLINE__`.
    /// When `gnu89` is false (default), `__GNUC_STDC_INLINE__` remains defined.
    /// GCC sets `__GNUC_GNU_INLINE__` with `-fgnu89-inline` or `-std=gnu89`,
    /// and `__GNUC_STDC_INLINE__` with `-std=gnu99` and later.
    pub fn set_gnu89_inline(&mut self, gnu89: bool) {
        if gnu89 {
            self.macros.undefine("__GNUC_STDC_INLINE__");
            self.define_simple_macro("__GNUC_GNU_INLINE__", "1");
        } else {
            self.macros.undefine("__GNUC_GNU_INLINE__");
            self.define_simple_macro("__GNUC_STDC_INLINE__", "1");
        }
    }

    /// Define/undefine `__EXCEPTIONS` based on `-fexceptions` (GCC-compatible).
    /// GCC defines `__EXCEPTIONS` when exceptions are enabled (-fexceptions for C,
    /// always for C++ unless -fno-exceptions). glibc's stdio-lock.h selects its
    /// lock-helper variant via `#ifdef __EXCEPTIONS`.
    pub fn set_exceptions(&mut self, enabled: bool) {
        if enabled {
            self.define_simple_macro("__EXCEPTIONS", "1");
        } else {
            self.macros.undefine("__EXCEPTIONS");
        }
    }

    /// Define __OPTIMIZE__ and __OPTIMIZE_SIZE__ based on the optimization level.
    ///
    /// GCC defines __OPTIMIZE__ for any optimization level >= 1 (-O, -O1, -O2, -O3, -Os, -Oz).
    /// GCC defines __OPTIMIZE_SIZE__ for -Os and -Oz.
    /// The Linux kernel relies on __OPTIMIZE__ for BUILD_BUG() and related compile-time
    /// assertion macros that expand to noreturn function calls when optimization is enabled.
    pub fn set_optimize(&mut self, optimize: bool, optimize_size: bool) {
        if optimize {
            self.define_simple_macro("__OPTIMIZE__", "1");
            self.macros.undefine("__NO_INLINE__");
        } else {
            self.macros.undefine("__OPTIMIZE__");
            // GCC predefines `__NO_INLINE__` exactly when it is not optimizing;
            // glibc's <string.h> and several allocators key `extern inline`
            // decisions off it.
            self.define_simple_macro("__NO_INLINE__", "1");
        }
        if optimize_size {
            self.define_simple_macro("__OPTIMIZE_SIZE__", "1");
        } else {
            self.macros.undefine("__OPTIMIZE_SIZE__");
        }
    }

    /// Define `__FAST_MATH__` when *every* unsafe-FP sub-contract the driver
    /// models is active. The argument is the derived source-visible contract,
    /// not the raw umbrella bit: `-ffast-math -fmath-errno` still reassociates
    /// code, but GCC 16.2 / Clang 23.1.5 withdraw the macro so headers do not
    /// take a fast-math-only branch. Ordinary optimization levels and the
    /// individual `-fassociative-math` / `-funsafe-math-optimizations`
    /// spellings must not define it.
    pub fn set_fast_math_macro(&mut self, enabled: bool) {
        if enabled {
            self.define_simple_macro("__FAST_MATH__", "1");
        } else {
            self.macros.undefine("__FAST_MATH__");
        }
    }

    /// `__FINITE_MATH_ONLY__` is defined by GCC 16.2 and Clang 23.1.5 on
    /// *every* command line, with value 0 or 1. The static table supplies the
    /// strict default ("0"); this only has to redefine it to "1" when
    /// `-ffinite-math-only` (possibly implied by `-ffast-math` / `-Ofast`) is
    /// active. Source such as glibc's math headers branches on this value.
    pub fn set_finite_math_only(&mut self, enabled: bool) {
        self.define_simple_macro("__FINITE_MATH_ONLY__", if enabled { "1" } else { "0" });
    }

    /// `__NO_MATH_ERRNO__` is defined exactly when `-fno-math-errno` (possibly
    /// implied by `-ffast-math` / `-Ofast`) is in force; both oracles leave it
    /// undefined for the C default. It is a presence test in real headers, so
    /// it must be undefined rather than defined as 0.
    pub fn set_no_math_errno(&mut self, enabled: bool) {
        if enabled {
            self.define_simple_macro("__NO_MATH_ERRNO__", "1");
        } else {
            self.macros.undefine("__NO_MATH_ERRNO__");
        }
    }

    /// Install every remaining source-visible fast-math sub-option macro in one
    /// call.
    ///
    /// The five are one contract and must never be installed piecemeal: a
    /// caller that updates four of them leaves the fifth describing a state the
    /// compiler is no longer in, and the resulting macro set is one no oracle
    /// ever produces. One POD argument makes the call total — there is no
    /// partial application to get wrong — and keeps the driver-side derivation
    /// (`Driver::fast_math_macro_active` and friends) as the only place that
    /// decides what the flags mean.
    pub fn set_fast_math_sub_macros(&mut self, m: FastMathSubMacros) {
        for (name, on) in [
            ("__NO_SIGNED_ZEROS__", m.no_signed_zeros),
            ("__NO_TRAPPING_MATH__", m.no_trapping_math),
            ("__RECIPROCAL_MATH__", m.reciprocal_math),
            ("__ASSOCIATIVE_MATH__", m.associative_math),
            ("__ROUNDING_MATH__", m.rounding_math),
        ] {
            if on {
                self.define_simple_macro(name, "1");
            } else {
                self.macros.undefine(name);
            }
        }
        // The Annex F conformance claim is the one *withdrawal* in the group:
        // GCC 16.2 undefines the four standard macros but redefines the two
        // `__GCC_IEC_559*` ones to 0 rather than removing them, because they
        // are value tests (`#if __GCC_IEC_559 > 0`) in headers that assume the
        // macro exists. `__FLT_IS_IEC_60559__` / `__DBL_IS_IEC_60559__` /
        // `__LDBL_IS_IEC_60559__` are *not* withdrawn — GCC keeps them at 1
        // under `-ffast-math` — so they stay in the static table untouched.
        for (name, value) in IEC_559_CLAIM_MACROS {
            if m.iec_559 {
                self.define_simple_macro(name, value);
            } else {
                self.macros.undefine(name);
            }
        }
        for (name, value) in IEC_559_COMPLEX_CLAIM_MACROS {
            if m.iec_559_complex {
                self.define_simple_macro(name, value);
            } else {
                self.macros.undefine(name);
            }
        }
        self.define_simple_macro("__GCC_IEC_559", if m.iec_559 { "2" } else { "0" });
        self.define_simple_macro(
            "__GCC_IEC_559_COMPLEX",
            if m.iec_559_complex { "2" } else { "0" },
        );
    }

    /// Define or undefine __CET__ based on -fcf-protection.
    ///
    /// GCC defines `__CET__` ONLY when -fcf-protection is active (=1 branch,
    /// =2 return, =3 full); `-fcf-protection=none` or absence leaves it
    /// undefined. lccc used to predefine __CET__=3 unconditionally (for
    /// libffi's ENDBR_PRESENT), which dragged CET-only code into builds that
    /// disabled it: glibc --disable-cet compiles rtld WITHOUT dl-cet.c, but
    /// sysdeps/x86_64/sysdep.h saw __CET__ and made dl_main call
    /// _dl_cet_check/_dl_cet_setup_features — undefined symbols at the ld.so
    /// link.
    pub fn set_cet(&mut self, value: Option<&str>) {
        match value {
            Some(v) => self.define_simple_macro("__CET__", v),
            None => self.macros.undefine("__CET__"),
        }
    }

    /// Define or undefine GCC stack-protector feature macros (`__SSP*__`).
    pub fn set_ssp(&mut self, mac: Option<(&str, &str)>) {
        for name in [
            "__SSP__",
            "__SSP_ALL__",
            "__SSP_STRONG__",
            "__SSP_EXPLICIT__",
        ] {
            self.macros.undefine(name);
        }
        if let Some((name, val)) = mac {
            self.define_simple_macro(name, val);
        }
    }

    /// Define or undefine __PIC__/__pic__ based on whether PIC mode is active.
    /// GCC defines these to 1 for -fpic and 2 for -fPIC; we always use 2.
    /// When PIC is disabled (e.g. -fno-PIC), these must not be defined, as
    /// kernel code (RIP_REL_REF) checks `#ifndef __pic__` to decide whether
    /// to use RIP-relative inline asm for position-independent references.
    pub fn set_pic(&mut self, enabled: bool) {
        if enabled {
            self.define_simple_macro("__PIC__", "2");
            self.define_simple_macro("__pic__", "2");
        } else {
            self.macros.undefine("__PIC__");
            self.macros.undefine("__pic__");
        }
    }

    /// Define or undefine GCC-compatible PIE macros. PIE also defines PIC, but
    /// the driver calls the two setters separately so explicit `-fPIC` does
    /// not falsely advertise `__PIE__`.
    pub fn set_pie(&mut self, enabled: bool) {
        if enabled {
            self.define_simple_macro("__PIE__", "2");
            self.define_simple_macro("__pie__", "2");
        } else {
            self.macros.undefine("__PIE__");
            self.macros.undefine("__pie__");
        }
    }

    /// Define/undefine the baseline SSE/MMX macros to the invocation's
    /// resolved levels. The baseline macros are pre-defined in
    /// PREDEFINED_OBJECT_MACROS (the x86 default state: SSE/SSE2/MMX all on),
    /// so an OFF level must actively UNDEFINE its macro — the old
    /// `-mno-sse` early return left `__SSE2__` visible and the kernel's NAP
    /// governor compiled its `#ifdef __SSE2__` vector-extension code in a
    /// translation unit built with FPU_KILL_FLAGS, i.e. SSE codegen was both
    /// requested-off and semantically unavailable (idle context, no
    /// kernel_fpu_begin()).
    ///
    /// The levels are independent (GCC 16.2 / Clang 23.1.3, measured):
    /// i386 `-mno-sse2` keeps `__SSE__`; i386 `-march=i686` (and other
    /// pre-SSE `-march=` spellings) drops `__SSE__`, `__SSE2__` AND `__MMX__`;
    /// `-mno-sse` never touches `__MMX__` (MMX is independent of SSE).
    /// `__MMX_WITH_SSE__` is x86-64-only (neither oracle defines it for
    /// i386) and follows the SSE2 level, not the SSE1 level (GCC 16.2,
    /// measured: `-m32 -mno-sse2` keeps `__SSE__` but drops it). The `_MATH`
    /// pair follows lccc's scalar FP codegen (`apply_sse_macro_levels`).
    /// Must be called after `set_target()` (it reads the active arch).
    pub fn set_sse_macros(&mut self, sse_on: bool, sse2_on: bool, mmx_on: bool) {
        let is_x86_64 = self.macros.is_defined("__x86_64__");

        apply_sse_macro_levels(&mut self.macros, is_x86_64, sse_on, sse2_on, mmx_on);
    }

    /// Publish `__FXSR__` for the active x86 target (the driver resolves
    /// the level: always on x86-64, the `-march` row's Fxsr bit on i686;
    /// measured against GCC 16.2, which ignores -mno-sse/-mno-mmx/
    /// -mgeneral-regs-only for this macro). No-op on non-x86 targets.
    pub fn set_fxsr_macro(&mut self, on: bool) {
        let is_x86 = self.macros.is_defined("__x86_64__") || self.macros.is_defined("__i386__");
        if !is_x86 {
            return;
        }
        if on {
            self.define_simple_macro("__FXSR__", "1");
        } else {
            self.macros.undefine("__FXSR__");
        }
    }

    /// Define `__XSAVE__` for the active x86 target.
    ///
    /// XSAVE is its own CPUID bit (leaf 1, ECX 26) with its own `-mxsave`
    /// flag, and it is *not* implied by AVX: Goldmont, Goldmont Plus,
    /// Tremont, Lujiazui and Bobcat (`btver1`) carry it without AVX, while
    /// `-mavx -mno-xsave` keeps AVX and drops it — so deriving the macro from
    /// the AVX level, as an earlier draft of this gate did, is wrong in both
    /// directions (measured, gcc-16.2 `-dM -E`, six `(CPU, mode)` rows
    /// diverged). The driver resolves the bit from the `-march=` row and the
    /// `-mxsave`/`-mno-xsave` pair. No-op on non-x86 targets, like
    /// [`Self::set_fxsr_macro`].
    pub fn set_xsave_macro(&mut self, on: bool) {
        let is_x86 = self.macros.is_defined("__x86_64__") || self.macros.is_defined("__i386__");
        if !is_x86 {
            return;
        }
        if on {
            self.define_simple_macro("__XSAVE__", "1");
        } else {
            self.macros.undefine("__XSAVE__");
        }
    }

    /// Define extended SIMD feature macros (__SSE3__, __AVX__, __AVX2__, etc.)
    /// when the corresponding -msse3, -mavx, -mavx2 flags are passed.
    /// Projects like blosc use #ifdef __AVX2__ to select optimized code paths.
    /// Must be called after set_sse_macros().
    pub fn set_extended_simd_macros(
        &mut self,
        sse3: bool,
        ssse3: bool,
        sse4_1: bool,
        sse4_2: bool,
        crc32: bool,
        avx: bool,
        avx2: bool,
        aes: bool,
        pclmul: bool,
        sha: bool,
        f16c: bool,
        fma: bool,
        bmi: bool,
        bmi2: bool,
        lzcnt: bool,
        popcnt: bool,
        movbe: bool,
        rdrnd: bool,
        avx512f: bool,
        avx512cd: bool,
        avx512dq: bool,
        avx512bw: bool,
        avx512vl: bool,
        avx512ifma: bool,
        avx512vbmi: bool,
        avx512vbmi2: bool,
        avx512vnni: bool,
        avx512bitalg: bool,
        avx512vpopcntdq: bool,
        avx512bf16: bool,
        avx512fp16: bool,
        avx512er: bool,
        avx512pf: bool,
        avx512vp2intersect: bool,
        avx512bmm: bool,
        avxvnni: bool,
        avxifma: bool,
        avxneconvert: bool,
        avx10_1: bool,
        avx10_2: bool,
        gfni: bool,
        vaes: bool,
        vpclmulqdq: bool,
        avxvnniint8: bool,
        avxvnniint16: bool,
        sha512: bool,
        sm3: bool,
        sm4: bool,
        movrs: bool,
        amx_tile: bool,
        amx_int8: bool,
        amx_bf16: bool,
        cmpccxadd: bool,
        apxf: bool,
        user_msr: bool,
    ) {
        // Only define SSE/AVX macros for x86 targets.
        let is_x86 = self.macros.is_defined("__x86_64__") || self.macros.is_defined("__i386__");
        if !is_x86 {
            return;
        }
        if sse3 {
            self.define_simple_macro("__SSE3__", "1");
        }
        if ssse3 {
            self.define_simple_macro("__SSSE3__", "1");
        }
        if sse4_1 {
            self.define_simple_macro("__SSE4_1__", "1");
        }
        if sse4_2 {
            self.define_simple_macro("__SSE4_2__", "1");
        }
        // `__CRC32__` is announced by the SSE4.2 grant, but NOT only by it:
        // GCC 16.2's `-mgeneral-regs-only` keeps it when SSE4.2 was live
        // (the GPR-only instructions survive the SSE denial), and then the
        // SSE4.2 macro is gone while this one stays. Measured across all
        // `-march=` names and a 3-option grid, -m64 and -m32; the caller
        // supplies the resolved value.
        if crc32 {
            self.define_simple_macro("__CRC32__", "1");
        }
        if avx {
            self.define_simple_macro("__AVX__", "1");
        }
        if avx2 {
            self.define_simple_macro("__AVX2__", "1");
        }
        if aes {
            self.define_simple_macro("__AES__", "1");
        }
        if pclmul {
            self.define_simple_macro("__PCLMUL__", "1");
        }
        if sha {
            self.define_simple_macro("__SHA__", "1");
        }
        if f16c {
            self.define_simple_macro("__F16C__", "1");
        }
        if fma {
            self.define_simple_macro("__FMA__", "1");
        }
        if bmi {
            self.define_simple_macro("__BMI__", "1");
        }
        if bmi2 {
            self.define_simple_macro("__BMI2__", "1");
        }
        if lzcnt {
            self.define_simple_macro("__LZCNT__", "1");
        }
        // GCC defines __POPCNT__ under -mpopcnt (the codegen lowering is
        // resolved-popcnt-gated; the macro must mirror it so #ifdef-guarded
        // _mm_popcnt_* paths agree with the scalar contract).
        if popcnt {
            self.define_simple_macro("__POPCNT__", "1");
        }
        if movbe {
            self.define_simple_macro("__MOVBE__", "1");
        }
        if rdrnd {
            self.define_simple_macro("__RDRND__", "1");
        }
        // AVX-512 family macros.
        if avx512f {
            self.define_simple_macro("__AVX512F__", "1");
        }
        if avx512cd {
            self.define_simple_macro("__AVX512CD__", "1");
        }
        if avx512dq {
            self.define_simple_macro("__AVX512DQ__", "1");
        }
        if avx512bw {
            self.define_simple_macro("__AVX512BW__", "1");
        }
        if avx512vl {
            self.define_simple_macro("__AVX512VL__", "1");
            // EVEX-encoded 256-bit forms exist exactly when AVX-512VL does
            // (`-mavx512vl`; `-mavx512f` alone has EVEX only at 512 bits, and
            // GCC likewise defines `__EVEX256__` without it — measured on
            // every AVX-512 CPU row).
            self.define_simple_macro("__EVEX256__", "1");
        }
        if avx512ifma {
            self.define_simple_macro("__AVX512IFMA__", "1");
        }
        if avx512vbmi {
            self.define_simple_macro("__AVX512VBMI__", "1");
        }
        if avx512vbmi2 {
            self.define_simple_macro("__AVX512VBMI2__", "1");
        }
        if avx512vnni {
            self.define_simple_macro("__AVX512VNNI__", "1");
        }
        if avx512bitalg {
            self.define_simple_macro("__AVX512BITALG__", "1");
        }
        if avx512vpopcntdq {
            self.define_simple_macro("__AVX512VPOPCNTDQ__", "1");
        }
        if avx512bf16 {
            self.define_simple_macro("__AVX512BF16__", "1");
        }
        if avx512fp16 {
            self.define_simple_macro("__AVX512FP16__", "1");
        }
        if avx512er {
            self.define_simple_macro("__AVX512ER__", "1");
        }
        if avx512pf {
            self.define_simple_macro("__AVX512PF__", "1");
        }
        if avx512vp2intersect {
            self.define_simple_macro("__AVX512VP2INTERSECT__", "1");
        }
        if avx512bmm {
            self.define_simple_macro("__AVX512BMM__", "1");
        }
        // AVX-VNNI / AVX10 / GFNI / VAES / VPCLMULQDQ macros.
        if avxvnni {
            self.define_simple_macro("__AVXVNNI__", "1");
        }
        if avxifma {
            self.define_simple_macro("__AVXIFMA__", "1");
        }
        if avxneconvert {
            self.define_simple_macro("__AVXNECONVERT__", "1");
        }
        if avx10_1 {
            self.define_simple_macro("__AVX10_1__", "1");
        }
        if avx10_2 {
            self.define_simple_macro("__AVX10_2__", "1");
        }
        if gfni {
            self.define_simple_macro("__GFNI__", "1");
        }
        if vaes {
            self.define_simple_macro("__VAES__", "1");
        }
        if vpclmulqdq {
            self.define_simple_macro("__VPCLMULQDQ__", "1");
        }
        if avxvnniint8 {
            self.define_simple_macro("__AVXVNNIINT8__", "1");
        }
        if avxvnniint16 {
            self.define_simple_macro("__AVXVNNIINT16__", "1");
        }
        if sha512 {
            self.define_simple_macro("__SHA512__", "1");
        }
        if sm3 {
            self.define_simple_macro("__SM3__", "1");
        }
        if sm4 {
            self.define_simple_macro("__SM4__", "1");
        }
        if movrs {
            self.define_simple_macro("__MOVRS__", "1");
        }
        if amx_tile {
            self.define_simple_macro("__AMX_TILE__", "1");
        }
        if amx_int8 {
            self.define_simple_macro("__AMX_INT8__", "1");
        }
        if amx_bf16 {
            self.define_simple_macro("__AMX_BF16__", "1");
        }
        if cmpccxadd {
            self.define_simple_macro("__CMPCCXADD__", "1");
        }
        if apxf {
            self.define_simple_macro("__APX_F__", "1");
        }
        // USERMSR (URDMSR/UWRMSR) uses no SSE state: GCC keeps `__USER_MSR__`
        // under `-mno-sse`, `-mno-sse2` and `-mgeneral-regs-only` (measured).
        if user_msr {
            self.define_simple_macro("__USER_MSR__", "1");
        }
    }

    /// Set the target architecture, updating predefined macros and include paths.
    fn undefine_x86_baseline_macros(&mut self) {
        for m in [
            "__x86_64__",
            "__x86_64",
            "__amd64__",
            "__amd64",
            "__CET__",
            "__SSE__",
            "__SSE2__",
            "__MMX__",
            "__SSE_MATH__",
            "__SSE2_MATH__",
        ] {
            self.macros.undefine(m);
        }
    }

    pub fn set_target(&mut self, target: &str) {
        self.invalidate_include_search();
        // Predefined GNU assertions are a target property (GCC's
        // config/{linux.h,i386/i386-c.cc}); command-line -A options are
        // applied after target selection, so reseeding here cannot lose them.
        self.assertions = super::assertions::AssertionTable::for_target(target);
        match target {
            "aarch64" => {
                self.undefine_x86_baseline_macros();
                // Define aarch64 macros
                self.define_simple_macro("__aarch64__", "1");
                self.define_simple_macro("__ARM_64BIT_STATE", "1");
                self.define_simple_macro("__ARM_ARCH", "8");
                self.define_simple_macro("__ARM_ARCH_8A", "1");
                self.define_simple_macro("__ARM_ARCH_ISA_A64", "1");
                self.define_simple_macro("__ARM_ARCH_PROFILE", "65"); // 'A'
                // Floating-point and SIMD
                self.define_simple_macro("__ARM_FP", "14"); // 0b1110: half+single+double precision
                self.define_simple_macro("__ARM_NEON", "1");
                self.define_simple_macro("__ARM_FP16_ARGS", "1");
                self.define_simple_macro("__ARM_FP16_FORMAT_IEEE", "1");
                // ABI
                self.define_simple_macro("__ARM_PCS_AAPCS64", "1");
                self.define_simple_macro("__ARM_SIZEOF_MINIMAL_ENUM", "4");
                self.define_simple_macro(
                    "__ARM_SIZEOF_WCHAR_T",
                    crate::common::types::wchar_sizeof(),
                );
                // Features
                self.define_simple_macro("__ARM_FEATURE_CLZ", "1");
                self.define_simple_macro("__ARM_FEATURE_FMA", "1");
                self.define_simple_macro("__ARM_FEATURE_IDIV", "1");
                self.define_simple_macro("__ARM_FEATURE_NUMERIC_MAXMIN", "1");
                self.define_simple_macro("__ARM_FEATURE_UNALIGNED", "1");
                self.define_simple_macro("__ARM_ALIGN_MAX_PWR", "28");
                self.define_simple_macro("__ARM_ALIGN_MAX_STACK_PWR", "16");
                self.define_simple_macro("__AARCH64EL__", "1");
                self.define_simple_macro("__AARCH64_CMODEL_SMALL__", "1");
                // Replace x86 include paths with aarch64 paths
                // Keep GCC's private include/ directory when no target
                // sysroot is installed: stdbool.h, stdarg.h, stddef.h and
                // iso646.h are target-neutral, and dropping every x86_64 path
                // (as this branch used to do) made a cross compile without a
                // cross sysroot unable to preprocess even the simplest
                // translation unit (gcc.c-torture/compile/20010114-2.c,
                // pr38123.c, ...). The i686 branch has always kept it.
                // Target-specific sysroots are inserted BEFORE it by
                // insert_arch_paths_after_bundled, so they take precedence;
                // x86_64 *glibc* multiarch headers are still removed because
                // bits/wordsize.h there encodes __WORDSIZE for __x86_64__.
                self.system_include_paths
                    .retain(|p| keeps_cross_target_include(&p.to_string_lossy()));
                let aarch64_paths = [
                    "/usr/lib/gcc/aarch64-linux-gnu/16/include",
                    "/usr/lib/gcc/aarch64-linux-gnu/15/include",
                    "/usr/lib/gcc/aarch64-linux-gnu/14/include",
                    "/usr/lib/gcc/aarch64-linux-gnu/13/include",
                    "/usr/lib/gcc/aarch64-linux-gnu/12/include",
                    "/usr/lib/gcc/aarch64-linux-gnu/11/include",
                    "/usr/lib/gcc-cross/aarch64-linux-gnu/16/include",
                    "/usr/lib/gcc-cross/aarch64-linux-gnu/15/include",
                    "/usr/lib/gcc-cross/aarch64-linux-gnu/14/include",
                    "/usr/lib/gcc-cross/aarch64-linux-gnu/13/include",
                    "/usr/lib/gcc-cross/aarch64-linux-gnu/12/include",
                    "/usr/lib/gcc-cross/aarch64-linux-gnu/11/include",
                    "/usr/aarch64-linux-gnu/include",
                    "/usr/include/aarch64-linux-gnu",
                ];
                self.insert_arch_paths_after_bundled(&aarch64_paths);
                // `__GCC_ASM_FLAG_OUTPUTS__` and the rest of the common set
                // stay defined here: GCC defines the flag-output macro on
                // AArch64 as well, and this back end implements `=@cc<cond>`
                // with `CSET`.
                //
                // AArch64 uses IEEE 754 binary128 for long double (not x87 80-bit)
                self.override_ldbl_binary128();
            }
            "riscv64" => {
                // Remove x86 macros
                self.macros.undefine("__x86_64__");
                self.macros.undefine("__x86_64");
                self.macros.undefine("__amd64__");
                self.macros.undefine("__amd64");
                self.macros.undefine("__CET__");
                self.macros.undefine("__SSE__");
                self.macros.undefine("__SSE2__");
                self.macros.undefine("__MMX__");
                self.macros.undefine("__SSE_MATH__");
                self.macros.undefine("__SSE2_MATH__");
                // No condition register on RISC-V, hence no flag outputs: GCC
                // does not define `__GCC_ASM_FLAG_OUTPUTS__` here either, and a
                // header that saw it would emit an `asm` this parser rejects.
                self.macros.undefine("__GCC_ASM_FLAG_OUTPUTS__");
                // Define riscv64 macros
                self.define_simple_macro("__riscv", "1");
                self.define_simple_macro("__riscv_xlen", "64");
                // Floating-point: double-precision (D extension)
                self.define_simple_macro("__riscv_flen", "64");
                self.define_simple_macro("__riscv_float_abi_double", "1");
                self.define_simple_macro("__riscv_fdiv", "1");
                self.define_simple_macro("__riscv_fsqrt", "1");
                // ISA extensions (RV64GC = IMAFDCZicsr_Zifencei)
                self.define_simple_macro("__riscv_atomic", "1");
                self.define_simple_macro("__riscv_mul", "1");
                self.define_simple_macro("__riscv_muldiv", "1");
                self.define_simple_macro("__riscv_div", "1");
                self.define_simple_macro("__riscv_compressed", "1");
                // Extension version macros (XYYYZZZZ format: e.g. 2001000 = v2.1.0)
                self.define_simple_macro("__riscv_i", "2001000");
                self.define_simple_macro("__riscv_m", "2000000");
                self.define_simple_macro("__riscv_a", "2001000");
                self.define_simple_macro("__riscv_f", "2002000");
                self.define_simple_macro("__riscv_d", "2002000");
                self.define_simple_macro("__riscv_c", "2000000");
                self.define_simple_macro("__riscv_zicsr", "2000000");
                self.define_simple_macro("__riscv_zifencei", "2000000");
                self.define_simple_macro("__riscv_arch_test", "1");
                self.define_simple_macro("__riscv_cmodel_medany", "1");
                // Replace x86 include paths with riscv64 paths
                // Keep GCC's private include/ directory when no target
                // sysroot is installed: stdbool.h, stdarg.h, stddef.h and
                // iso646.h are target-neutral, and dropping every x86_64 path
                // (as this branch used to do) made a cross compile without a
                // cross sysroot unable to preprocess even the simplest
                // translation unit (gcc.c-torture/compile/20010114-2.c,
                // pr38123.c, ...). The i686 branch has always kept it.
                // Target-specific sysroots are inserted BEFORE it by
                // insert_arch_paths_after_bundled, so they take precedence;
                // x86_64 *glibc* multiarch headers are still removed because
                // bits/wordsize.h there encodes __WORDSIZE for __x86_64__.
                self.system_include_paths
                    .retain(|p| keeps_cross_target_include(&p.to_string_lossy()));
                let riscv_paths = [
                    "/usr/lib/gcc/riscv64-linux-gnu/16/include",
                    "/usr/lib/gcc/riscv64-linux-gnu/15/include",
                    "/usr/lib/gcc/riscv64-linux-gnu/14/include",
                    "/usr/lib/gcc/riscv64-linux-gnu/13/include",
                    "/usr/lib/gcc/riscv64-linux-gnu/12/include",
                    "/usr/lib/gcc/riscv64-linux-gnu/11/include",
                    "/usr/lib/gcc-cross/riscv64-linux-gnu/16/include",
                    "/usr/lib/gcc-cross/riscv64-linux-gnu/15/include",
                    "/usr/lib/gcc-cross/riscv64-linux-gnu/14/include",
                    "/usr/lib/gcc-cross/riscv64-linux-gnu/13/include",
                    "/usr/lib/gcc-cross/riscv64-linux-gnu/12/include",
                    "/usr/lib/gcc-cross/riscv64-linux-gnu/11/include",
                    "/usr/riscv64-linux-gnu/include",
                    "/usr/include/riscv64-linux-gnu",
                ];
                self.insert_arch_paths_after_bundled(&riscv_paths);
                // RISC-V uses IEEE 754 binary128 for long double (not x87 80-bit)
                self.override_ldbl_binary128();
            }
            "i686" | "i386" => self.apply_i686_target(),
            _ => {
                // x86_64 is already the default
            }
        }
    }

    /// Apply the i686/i386 (ILP32) target overrides.
    ///
    /// Split out of `set_target`, whose arm had grown past the file's
    /// function-length budget; the sequence is order-sensitive (the x86-64
    /// spellings are undone or replaced one by one), so it stays together.
    fn apply_i686_target(&mut self) {
        // Remove x86-64 macros (keep x86 general macros)
        self.macros.undefine("__x86_64__");
        self.macros.undefine("__x86_64");
        self.macros.undefine("__amd64__");
        self.macros.undefine("__amd64");
        self.macros.undefine("__LP64__");
        self.macros.undefine("_LP64");
        self.macros.undefine("__SIZEOF_INT128__");
        // i686 baseline does not include SSE (GCC only enables SSE with
        // -march=pentium4 or higher). Remove SSE macros to match GCC.
        self.macros.undefine("__SSE__");
        self.macros.undefine("__SSE2__");
        self.macros.undefine("__MMX__");
        self.macros.undefine("__SSE_MATH__");
        self.macros.undefine("__SSE2_MATH__");
        // i686-linux-gnu-gcc -m32 does NOT define __CET__ (CET is
        // disabled by -m32).  We must match this because .S assembly
        // files are assembled by GCC, and if the C code expects
        // ENDBR_PRESENT (44-byte trampolines) but the assembly
        // produces non-ENDBR trampolines (40 bytes), the mismatch
        // causes crashes (e.g. libffi closures).
        self.macros.undefine("__CET__");
        // Define i686/i386 macros
        self.define_simple_macro("__i386__", "1");
        self.define_simple_macro("__i386", "1");
        self.define_simple_macro("i386", "1");
        self.define_simple_macro("__i686__", "1");
        self.define_simple_macro("__i686", "1");
        self.define_simple_macro("__ILP32__", "1");
        self.define_simple_macro("_ILP32", "1");
        // ILP32 data model: pointer/long/size_t are 4 bytes
        self.define_simple_macro("__SIZEOF_POINTER__", "4");
        self.define_simple_macro("__SIZEOF_LONG__", "4");
        self.define_simple_macro("__SIZEOF_SIZE_T__", "4");
        self.define_simple_macro("__SIZEOF_PTRDIFF_T__", "4");
        // Long double is 12 bytes on i686 (80-bit x87 + 4 bytes padding)
        self.define_simple_macro("__SIZEOF_LONG_DOUBLE__", "12");
        // The 80-bit x87 format is 12 bytes (10 payload + 2 padding) on
        // i386; the x86-64 table's 16 is the 128-bit format.
        self.define_simple_macro("__SIZEOF_FLOAT80__", "12");
        // ILP32 width and suffix overrides. The x86-64 table spells every
        // 64-bit limit with a single `L` and defines the pointer-width
        // limits from the LP64 model; on ILP32 `long` is 32 bits, so
        // `0x7fffffffffffffffL` would name a 32-bit constant and
        // `__INT64_C(x)` would build a `long` that cannot hold it.
        // Values and spellings measured against `gcc-16 -m32 -dM -E`
        // (2026-10-28).
        self.define_simple_macro("__INTPTR_MAX__", "0x7fffffff");
        self.define_simple_macro("__UINTPTR_MAX__", "0xffffffffU");
        self.define_simple_macro("__INT_FAST16_MAX__", "0x7fffffff");
        self.define_simple_macro("__UINT_FAST16_MAX__", "0xffffffffU");
        self.define_simple_macro("__INT_FAST32_MAX__", "0x7fffffff");
        self.define_simple_macro("__UINT_FAST32_MAX__", "0xffffffffU");
        // `int_fast32_t` is `unsigned int` here, not `unsigned long`.
        self.define_simple_macro("__UINT_FAST32_TYPE__", "unsigned int");
        self.define_simple_macro("__INT64_MAX__", "0x7fffffffffffffffLL");
        self.define_simple_macro("__UINT64_MAX__", "0xffffffffffffffffULL");
        self.define_simple_macro("__INT_LEAST64_MAX__", "0x7fffffffffffffffLL");
        self.define_simple_macro("__UINT_LEAST64_MAX__", "0xffffffffffffffffULL");
        self.define_simple_macro("__INT_FAST64_MAX__", "0x7fffffffffffffffLL");
        self.define_simple_macro("__UINT_FAST64_MAX__", "0xffffffffffffffffULL");
        self.define_simple_macro("__INTMAX_MAX__", "0x7fffffffffffffffLL");
        self.define_simple_macro("__UINTMAX_MAX__", "0xffffffffffffffffULL");
        self.define_function_macro("__INT64_C", &["c"], "c ## LL");
        self.define_function_macro("__UINT64_C", &["c"], "c ## ULL");
        self.define_function_macro("__INTMAX_C", &["c"], "c ## LL");
        self.define_function_macro("__UINTMAX_C", &["c"], "c ## ULL");
        // Type limits for ILP32
        self.define_simple_macro("__LONG_MAX__", "2147483647L");
        self.define_simple_macro("__SIZE_MAX__", "4294967295U");
        self.define_simple_macro("__PTRDIFF_MAX__", "2147483647");
        // The unprefixed <limits.h>/<stdint.h> macros deliberately remain
        // absent. GCC predefines none of them in either data model: their
        // owner is the corresponding libc header, and exporting them here
        // makes a bare use compile only under LCCC (GP-05).
        // Type names for ILP32 (long is 32-bit, so many types change)
        self.define_simple_macro("__SIZE_TYPE__", "unsigned int");
        self.define_simple_macro("__PTRDIFF_TYPE__", "int");
        self.define_simple_macro("__INTMAX_TYPE__", "long long int");
        self.define_simple_macro("__UINTMAX_TYPE__", "long long unsigned int");
        self.define_simple_macro("__INT64_TYPE__", "long long int");
        self.define_simple_macro("__UINT64_TYPE__", "long long unsigned int");
        self.define_simple_macro("__INTPTR_TYPE__", "int");
        self.define_simple_macro("__UINTPTR_TYPE__", "unsigned int");
        self.define_simple_macro("__INT_LEAST64_TYPE__", "long long int");
        self.define_simple_macro("__UINT_LEAST64_TYPE__", "long long unsigned int");
        self.define_simple_macro("__INT_FAST16_TYPE__", "int");
        self.define_simple_macro("__INT_FAST32_TYPE__", "int");
        self.define_simple_macro("__INT_FAST64_TYPE__", "long long int");
        self.define_simple_macro("__UINT_FAST16_TYPE__", "unsigned int");
        self.define_simple_macro("__UINT_FAST64_TYPE__", "long long unsigned int");
        // Replace x86-64 include paths with i686 paths. The GCC
        // *header* directory must survive this filter: on multilib
        // layouts (Debian/Ubuntu gcc-multilib, which is also what
        // real `gcc -m32` uses) /usr/lib/gcc/x86_64-linux-gnu/<v>/
        // include serves BOTH word sizes — stddef.h, stdarg.h,
        // stdatomic.h and the -march-guarded intrinsic headers are
        // word-size-agnostic or macro-guarded. Dropping it left -m32
        // compiles without stddef.h/stdarg.h entirely. Only the
        // x86-64 *C library* dirs (glibc's /usr/include/x86_64-
        // linux-gnu bits) are x86-64-specific and get filtered.
        self.system_include_paths.retain(|p| {
            let s = p.to_string_lossy();
            if s.contains("/usr/lib/gcc/x86_64-") {
                return true;
            }
            !s.contains("x86_64")
        });
        let i686_paths = [
            "/usr/lib/gcc-cross/i686-linux-gnu/16/include",
            "/usr/lib/gcc-cross/i686-linux-gnu/15/include",
            "/usr/lib/gcc-cross/i686-linux-gnu/14/include",
            "/usr/lib/gcc-cross/i686-linux-gnu/13/include",
            "/usr/lib/gcc-cross/i686-linux-gnu/12/include",
            "/usr/lib/gcc-cross/i686-linux-gnu/11/include",
            "/usr/lib/gcc/i686-linux-gnu/16/include",
            "/usr/lib/gcc/i686-linux-gnu/15/include",
            "/usr/lib/gcc/i686-linux-gnu/14/include",
            "/usr/lib/gcc/i686-linux-gnu/13/include",
            "/usr/lib/gcc/i686-linux-gnu/12/include",
            "/usr/lib/gcc/i686-linux-gnu/11/include",
            "/usr/i686-linux-gnu/include",
            "/usr/include/i386-linux-gnu",
        ];
        let mapped: Vec<String> = i686_paths
            .iter()
            .map(|p| sysroot_candidate(p).to_string_lossy().into_owned())
            .collect();
        let mapped_refs: Vec<&str> = mapped.iter().map(String::as_str).collect();
        self.insert_arch_paths_after_bundled(&mapped_refs);
        // GNU --sysroot remaps the *generic* C-library include dirs
        // too, not only the arch-specific ones.  Without this the
        // unprefixed host /usr/include still answers first for
        // <stdio.h> & friends whenever the arch dirs don't carry the
        // header themselves, so a rootless multilib sysroot on a host
        // whose glibc headers are NOT single-tree i386-compatible
        // (Debian multiarch layouts, cross-only CI images) resolves
        // x86-64-flavored headers for i686 compiles and fails with
        // missing bits/*.h.  Mapped generic dirs are appended after
        // the arch dirs (still ahead of every unprefixed fallback);
        // with no LCCC_SYSROOT nothing changes at all.
        if std::env::var("LCCC_SYSROOT").is_ok_and(|r| !r.is_empty()) {
            const GENERIC_LIB_DIRS: [&str; 2] = ["/usr/local/include", "/usr/include"];
            let mapped_generic: Vec<String> = GENERIC_LIB_DIRS
                .iter()
                .map(|p| sysroot_candidate(p).to_string_lossy().into_owned())
                .collect();
            let generic_refs: Vec<&str> = mapped_generic.iter().map(String::as_str).collect();
            self.insert_arch_paths_after_bundled(&generic_refs);
        }
        // Override width macros for ILP32 (pointer/long/size_t/ptrdiff are 32-bit)
        self.define_simple_macro("__LONG_WIDTH__", "32");
        self.define_simple_macro("__PTRDIFF_WIDTH__", "32");
        self.define_simple_macro("__SIZE_WIDTH__", "32");
        self.define_simple_macro("__INTPTR_WIDTH__", "32");
        self.define_simple_macro("__INT_FAST16_WIDTH__", "32");
        self.define_simple_macro("__INT_FAST32_WIDTH__", "32");
        // i686 uses the same x87 80-bit long double format as x86-64
        // (LDBL macros are already set correctly), but sizeof differs (12 vs 16)

        // Swap the x86-64 multiarch include dir for the i386 one.
        // Debian puts the 32-bit `bits/` headers under
        // /usr/include/i386-linux-gnu, and the arm above deliberately
        // ships only arch-neutral paths, so without this every 32-bit
        // compile fails at `#include <stdio.h>` with
        // "bits/libc-header-start.h: No such file or directory" -- the
        // x86-64 dir would be searched first and is wrong for the ABI.
        // Order is preserved: the i386 dir takes the slot the x86-64
        // one occupied, so /usr/local/include still wins and /usr/include
        // is still the fallback.
        // Exact match on the /usr/include multiarch dir only.  A
        // substring test also caught /usr/lib/gcc/x86_64-linux-gnu/<ver>
        // /include, which holds GCC's own freestanding headers
        // (stddef.h, stdarg.h) and is *shared* between -m32 and -m64 --
        // replacing it broke every 32-bit compile on <stdio.h>.
        let mut swapped = false;
        for slot in self.system_include_paths.iter_mut() {
            if slot == std::path::Path::new("/usr/include/x86_64-linux-gnu") {
                *slot = sysroot_candidate("/usr/include/i386-linux-gnu");
                swapped = true;
                break;
            }
        }
        if !swapped {
            // No x86-64 multiarch dir was present (e.g. a bare
            // /usr/include install); insert the i386 dir ahead of
            // /usr/include so the 32-bit headers win.
            let at = self
                .system_include_paths
                .iter()
                .position(|p| p == std::path::Path::new("/usr/include"))
                .unwrap_or(self.system_include_paths.len());
            self.system_include_paths
                .insert(at, sysroot_candidate("/usr/include/i386-linux-gnu"));
        }
        // Debian multilib shares macro-selected libc/kernel headers under the
        // x86-64 tuple. Admit that tree only when its explicit 32-bit glibc
        // support marker exists; a pure 64-bit installation is not a fallback.
        let multilib = sysroot_candidate("/usr/include/x86_64-linux-gnu");
        let sysroot_multilib = multilib.join("gnu/stubs-32.h").is_file();
        if sysroot_multilib {
            self.system_include_paths.push(multilib.clone());
        }
        // A rootless biarch sysroot (scripts/ensure_i386_multilib_safe.sh) ships
        // the 32-bit glibc stubs and crt/libgcc, but deliberately NOT the
        // arch-independent `bits/*.h`: those come from the live amd64 libc6-dev
        // and are word-size-selected by `bits/wordsize.h`. The wrapper recipe
        // passes `-idirafter /usr/include/x86_64-linux-gnu`; the driver must do
        // the same when LCCC_SYSROOT supplies the 32-bit marker, or <stdio.h>
        // resolves from the host while every `bits/*` include fails. Admit the
        // host tree only as a late fallback and only when it actually carries
        // the libc headers; the sysroot's stubs-32 still wins for `gnu/stubs-*`.
        if sysroot_multilib {
            let host_multilib = std::path::Path::new("/usr/include/x86_64-linux-gnu");
            if host_multilib.join("bits/libc-header-start.h").is_file()
                && !self.system_include_paths.iter().any(|p| p == host_multilib)
            {
                self.system_include_paths.push(host_multilib.to_path_buf());
            }
        }
    }

    /// Insert architecture-specific include paths, keeping the bundled include
    /// directory first so our simplified SSE/intrinsic headers take priority over
    /// the system GCC cross-compiler headers (which use unsupported builtins).
    fn insert_arch_paths_after_bundled(&mut self, arch_paths: &[&str]) {
        // Find the index after the bundled include dir (if present).
        // The bundled dir is always the first entry added by default_system_include_paths().
        let insert_pos = if let Some(bundled) = Self::bundled_include_dir() {
            self.system_include_paths
                .iter()
                .position(|p| *p == bundled)
                .map(|i| i + 1)
                .unwrap_or(0)
        } else {
            0
        };
        let mut offset = 0;
        for p in arch_paths {
            let path = PathBuf::from(p);
            if path.is_dir() {
                self.system_include_paths.insert(insert_pos + offset, path);
                offset += 1;
            }
        }
    }

    /// Override long double macros from x87 80-bit extended to IEEE 754 binary128.
    /// Called by set_target() for aarch64 and riscv64 which use quad precision.
    fn override_ldbl_binary128(&mut self) {
        // GCC predefined macros (__LDBL_*__)
        self.define_simple_macro("__LDBL_MANT_DIG__", "113");
        self.define_simple_macro("__LDBL_DIG__", "33");
        self.define_simple_macro(
            "__LDBL_EPSILON__",
            "1.92592994438723585305597794258492732e-34L",
        );
        self.define_simple_macro(
            "__LDBL_MAX__",
            "1.18973149535723176508575932662800702e+4932L",
        );
        self.define_simple_macro(
            "__LDBL_MIN__",
            "3.36210314311209350626267781732175260e-4932L",
        );
        self.define_simple_macro(
            "__LDBL_DENORM_MIN__",
            "6.47517511943802511092443895822764655e-4966L",
        );
        self.define_simple_macro("__LDBL_DECIMAL_DIG__", "36");
        self.define_simple_macro("__DECIMAL_DIG__", "36");
        // MIN_EXP, MAX_EXP, MIN_10_EXP, MAX_10_EXP are the same for x87 and binary128
        // (both use 15-bit exponent fields), so no override needed.

        // <float.h> macros (LDBL_*)
        self.define_simple_macro("LDBL_MANT_DIG", "113");
        self.define_simple_macro("LDBL_DIG", "33");
        self.define_simple_macro("DECIMAL_DIG", "36");
    }

    /// Override RISC-V preprocessor macros based on -mabi= and -march= flags.
    ///
    /// The kernel uses `-mabi=lp64` (soft-float ABI) and `-march=rv64imac...`
    /// (no F/D extensions). When these flags are set, we must adjust:
    /// - Float ABI macros: `__riscv_float_abi_soft` vs `__riscv_float_abi_double`
    /// - `__riscv_flen`: only defined when FPU is available
    /// - Extension macros: `__riscv_f`, `__riscv_d`, `__riscv_fdiv`, `__riscv_fsqrt`
    pub fn set_riscv_abi(&mut self, abi: &str) {
        match abi {
            "lp64" => {
                // Soft-float ABI (no FPU registers for argument passing).
                // Undefine double-float macros and define soft-float.
                self.macros.undefine("__riscv_float_abi_double");
                self.macros.undefine("__riscv_flen");
                self.macros.undefine("__riscv_fdiv");
                self.macros.undefine("__riscv_fsqrt");
                self.define_simple_macro("__riscv_float_abi_soft", "1");
            }
            "lp64f" => {
                // Single-float ABI.
                self.macros.undefine("__riscv_float_abi_double");
                self.define_simple_macro("__riscv_float_abi_single", "1");
                self.define_simple_macro("__riscv_flen", "32");
            }
            "lp64d" => {
                // Double-float ABI (default) - macros already set by set_target.
            }
            _ => {
                // Unknown ABI value - leave defaults (lp64d) in place.
                // This covers ilp32* ABIs and any future additions.
            }
        }
    }

    /// Override RISC-V extension macros based on -march= flag.
    ///
    /// The kernel uses -march=rv64imac... (no F/D extensions). When the march
    /// string doesn't contain 'f' or 'd' (or 'g' which implies both), we must
    /// remove F/D extension macros that set_target unconditionally defines.
    pub fn set_riscv_march(&mut self, march: &str) {
        // Extract the base ISA string (strip rv32/rv64 prefix for extension parsing).
        let exts = if let Some(rest) = march.strip_prefix("rv64") {
            rest
        } else if let Some(rest) = march.strip_prefix("rv32") {
            rest
        } else {
            march
        };
        // 'g' = imafd, so check for 'g' as well.
        // NOTE: This simple character check may false-positive on sub-extension names
        // (e.g., 'f' in "zifencei"). In practice, kernel -march strings use the
        // underscore-separated format (rv64imac_zicsr_zifencei) where single-letter
        // extensions precede the first underscore, so this heuristic works correctly.
        let has_f = exts.contains('f') || exts.contains('g');
        let has_d = exts.contains('d') || exts.contains('g');

        if !has_f {
            self.macros.undefine("__riscv_f");
            self.macros.undefine("__riscv_fdiv");
            self.macros.undefine("__riscv_fsqrt");
        }
        if !has_d {
            self.macros.undefine("__riscv_d");
        }
        if !has_f && !has_d {
            self.macros.undefine("__riscv_flen");
        }
    }
}

/// Apply the granular SSE/SSE2/MMX macro state to a preprocessor macro
/// table — the core of [`Preprocessor::set_sse_macros`], factored free so
/// the oracle-verified matrix is testable without a full preprocessor.
///
/// Non-x86 targets (no `__x86_64__` and no `__i386__`) get none of the
/// family at all. The level macros follow their levels exactly (see
/// `set_sse_macros` for the oracle provenance); the `_MATH` pair states
/// which scalar math lccc's codegen does in SSE (on i686 only F32, and only
/// with SSE2); `__MMX_WITH_SSE__` is granted only on x86-64, following the
/// SSE2 level (GCC 16.2, measured).
pub(crate) fn apply_sse_macro_levels(
    macros: &mut MacroTable,
    is_x86_64: bool,
    sse_on: bool,
    sse2_on: bool,
    mmx_on: bool,
) {
    if !is_x86_64 && !macros.is_defined("__i386__") {
        return;
    }

    let mut set = |name: &str, on: bool| {
        if on {
            macros.define(MacroDef {
                paste_origins: Default::default(),
                name: name.to_string(),
                is_function_like: false,
                params: Vec::new(),
                is_variadic: false,
                has_named_variadic: false,
                body: "1".to_string(),
            });
        } else {
            macros.undefine(name);
        }
    };
    set("__SSE__", sse_on);
    set("__SSE2__", sse2_on);
    set("__MMX__", mmx_on);
    // `_MATH`: SSE does the scalar float math, so it states lccc's own
    // codegen, not just the ISA level. x86-64 does F32/F64 in SSE/SSE2. The
    // i686 backend does F32 in SSE only with SSE2 (`sse2_scalar_enabled`;
    // an SSE1-only CPU stays on x87, `fmuls`) and F64 always on x87 (with
    // declared-type rounding), so `__SSE_MATH__` follows SSE2 and
    // `__SSE2_MATH__` is never defined: the GCC 16.2 macros of its
    // F32-in-SSE, F64-on-x87 mode (`-m32 -msse -mno-sse2 -mfpmath=sse`).
    // Copying Clang's i386 pair (it really does SSE2 math) told code keyed
    // on `__SSE2_MATH__` that doubles are never x87-evaluated.
    set("__SSE_MATH__", if is_x86_64 { sse_on } else { sse2_on });
    set("__SSE2_MATH__", is_x86_64 && sse2_on);
    // GCC 16.2, measured: x86-64-only, and it tracks the SSE2 level, NOT
    // the SSE1 level — `-mno-sse2` (SSE1 still granted) drops it, exactly
    // like `__SSE2__`; i386 never gets it, even at the x86-64 baseline
    // (`-m32` defines `__SSE2__` but not `__MMX_WITH_SSE__`).
    if is_x86_64 {
        set("__MMX_WITH_SSE__", mmx_on && sse2_on);
    }
}

#[cfg(test)]
mod sse_macro_tests {
    use super::*;
    use crate::frontend::preprocessor::macro_defs::{MacroDef, MacroTable};

    fn i386_table() -> MacroTable {
        let mut macros = MacroTable::new();
        macros.define(MacroDef {
            paste_origins: Default::default(),
            name: "__i386__".to_string(),
            is_function_like: false,
            params: Vec::new(),
            is_variadic: false,
            has_named_variadic: false,
            body: "1".to_string(),
        });
        macros
    }

    /// `[__SSE__, __SSE2__, __MMX__, __SSE_MATH__, __SSE2_MATH__, __MMX_WITH_SSE__]`
    fn defined_set(macros: &MacroTable) -> [bool; 6] {
        [
            macros.is_defined("__SSE__"),
            macros.is_defined("__SSE2__"),
            macros.is_defined("__MMX__"),
            macros.is_defined("__SSE_MATH__"),
            macros.is_defined("__SSE2_MATH__"),
            macros.is_defined("__MMX_WITH_SSE__"),
        ]
    }

    // Oracle-verified matrix (GCC 16.2 / Clang 23.1.3, i386 `-m32` family).
    // The driver resolves [sse, sse2, mmx]; `set_sse_macros` must publish
    // exactly the oracle macro set for the plain level macros. The `_MATH`
    // pair states lccc's i686 codegen (F32 in SSE with SSE2, F64 on x87):
    // `__SSE_MATH__` follows SSE2, `__SSE2_MATH__` never appears, as in
    // GCC 16.2's `-msse -mno-sse2 -mfpmath=sse` mode; `__MMX_WITH_SSE__`
    // is x86-64-only, so `set_sse_macros` (i386 path) never defines it.
    #[test]
    fn sse_macros_follow_granular_levels() {
        for (sse, sse2, mmx) in [
            (true, true, true),    // -m32 baseline (-march=x86-64 default)
            (true, false, true),   // -m32 -mno-sse2
            (false, false, true),  // -m32 -mno-sse
            (false, false, false), // -m32 -march=i686 (and -mgeneral-regs-only)
            (true, false, true),   // -m32 -march=i686 -msse: SSE revives, MMX with it
            (true, true, false),   // -m32 -march=i686 -msse2: SSE+MMX revive with SSE2
        ] {
            let mut macros = i386_table();
            apply_sse_macro_levels(&mut macros, false, sse, sse2, mmx);
            let d = defined_set(&macros);
            assert_eq!(
                d,
                [sse, sse2, mmx, sse2, false, false],
                "levels (sse={sse}, sse2={sse2}, mmx={mmx})"
            );
        }
    }

    // State tracking across changes: a state must clear what a prior state
    // defined and redefine what it grants — no stale level may survive.
    #[test]
    fn sse_macros_track_state_changes() {
        let mut macros = i386_table();
        apply_sse_macro_levels(&mut macros, false, true, true, true); // baseline
        apply_sse_macro_levels(&mut macros, false, false, false, false); // pre-SSE -march
        assert!(!macros.is_defined("__SSE__"));
        assert!(!macros.is_defined("__SSE2__"));
        assert!(!macros.is_defined("__MMX__"));
        assert!(!macros.is_defined("__SSE_MATH__"));
        assert!(!macros.is_defined("__SSE2_MATH__"));
        apply_sse_macro_levels(&mut macros, false, true, false, true); // -msse revival
        assert!(macros.is_defined("__SSE__"));
        assert!(macros.is_defined("__MMX__"));
        // SSE1 alone: F32 stays on x87.
        assert!(!macros.is_defined("__SSE_MATH__"));
        assert!(!macros.is_defined("__SSE2__"));
        assert!(!macros.is_defined("__SSE2_MATH__"));
        // `__MMX_WITH_SSE__` is published by the x86-64 path, never here.
        assert!(!macros.is_defined("__MMX_WITH_SSE__"));
    }

    // Driver-facing API: the same granular levels through the real
    // preprocessor (target state included).
    #[test]
    fn sse_only_i686_preserves_sse_but_not_sse2_macros() {
        let mut pp = Preprocessor::new();
        pp.set_target("i686");
        pp.set_sse_macros(true, false, true); // -m32 -mno-sse2
        assert!(pp.macros.is_defined("__SSE__"));
        assert!(!pp.macros.is_defined("__SSE2__"));
        assert!(!pp.macros.is_defined("__SSE2_MATH__"));
        assert!(pp.macros.is_defined("__MMX__"));

        pp.set_sse_macros(true, true, true); // -m32 baseline
        assert!(pp.macros.is_defined("__SSE__"));
        assert!(pp.macros.is_defined("__SSE2__"));
        // F32 in SSE, F64 on x87.
        assert!(pp.macros.is_defined("__SSE_MATH__"));
        assert!(!pp.macros.is_defined("__SSE2_MATH__"));

        pp.set_sse_macros(false, false, true); // -m32 -mno-sse (MMX keeps)
        assert!(!pp.macros.is_defined("__SSE__"));
        assert!(!pp.macros.is_defined("__SSE2__"));
        assert!(pp.macros.is_defined("__MMX__"));
    }

    #[test]
    fn sse2_denial_does_not_erase_independent_x86_64_sse_macros() {
        let mut pp = Preprocessor::new();
        pp.set_target("x86_64");
        pp.set_sse_macros(true, false, true); // -mno-sse2 on x86-64
        assert!(pp.macros.is_defined("__SSE__"));
        assert!(pp.macros.is_defined("__SSE_MATH__"));
        assert!(pp.macros.is_defined("__MMX__"));
        // GCC 16.2 (measured): `__MMX_WITH_SSE__` tracks the SSE2 level, so
        // the explicit SSE2 denial drops it even though SSE1 is preserved.
        assert!(!pp.macros.is_defined("__MMX_WITH_SSE__"));
        assert!(!pp.macros.is_defined("__SSE2__"));
        assert!(!pp.macros.is_defined("__SSE2_MATH__"));

        pp.set_sse_macros(true, true, true); // baseline again
        assert!(pp.macros.is_defined("__MMX_WITH_SSE__"));
        pp.set_sse_macros(true, false, true); // denial again clears it
        assert!(!pp.macros.is_defined("__MMX_WITH_SSE__"));
    }
}

#[cfg(test)]
mod cross_target_include_tests {
    use super::keeps_cross_target_include;

    /// The whole decision matrix: the two layouts that motivated the
    /// shape-based rule, the ABI-specific paths that must NOT survive, and
    /// the non-x86 paths that are unaffected. A hard-coded
    /// `/usr/lib/gcc/x86_64-` prefix fails case 4 (the CI oracle cache).
    #[test]
    fn only_target_neutral_paths_survive_a_cross_target_switch() {
        const CASES: &[(&str, bool)] = &[
            // GCC-private include dirs are target-neutral: KEEP.
            ("/usr/lib/gcc/x86_64-linux-gnu/12/include", true),
            ("/usr/lib/gcc/x86_64-redhat-linux/16/include", true),
            ("/usr/lib/gcc/x86_64-linux-gnu/12/include/", true),
            (
                "/home/runner/.cache/lccc/gcc-oracle/16.2/lib/gcc/x86_64-pc-linux-gnu/16.2.0/include",
                true,
            ),
            // Non-x86 paths are unaffected: KEEP.
            ("/usr/lib/gcc/aarch64-linux-gnu/16/include", true),
            ("/usr/lib/gcc/riscv64-linux-gnu/16/include", true),
            ("/usr/include", true),
            ("/usr/local/include", true),
            ("/opt/lccc/include", true),
            // ABI-specific x86_64 paths must be removed: DROP.
            ("/usr/include/x86_64-linux-gnu", false),
            ("/usr/include/x86_64-pc-linux-gnu", false),
            ("/usr/lib/gcc/x86_64-linux-gnu/12/include-fixed", false),
            ("/usr/lib/x86_64-linux-gnu", false),
            ("/opt/gcc/x86_64-wrappers", false),
        ];
        for (path, want) in CASES {
            assert_eq!(
                keeps_cross_target_include(path),
                *want,
                "include path {path}"
            );
        }
        assert_eq!(CASES.len(), 14, "decision matrix must stay explicit");
    }

    /// Total over degenerate spellings: no panic, no indexing, no accidental
    /// "no x86_64 means keep" escape for a truncated x86_64-only path.
    #[test]
    fn predicate_is_total_over_degenerate_spellings() {
        for path in [
            "",
            "x86_64",
            "/",
            "/gcc/",
            "x86_64/include",
            "/gcc/x86_64/include/",
        ] {
            let _ = keeps_cross_target_include(path);
        }
        assert!(keeps_cross_target_include("/gcc/x86_64/include/"));
        assert!(!keeps_cross_target_include("x86_64"));
        // A bare relative name has no arch marker, so it is kept; the
        // include-fixed DROP case needs the x86_64 marker (see CASES above).
        assert!(keeps_cross_target_include("include-fixed"));
        assert!(!keeps_cross_target_include("/gcc/x86_64/include-fixed"));
    }
}
