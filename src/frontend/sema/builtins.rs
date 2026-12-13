//! Maps GCC __builtin_* function names to their libc/standard equivalents.
//!
//! Many C programs use GCC builtins (e.g., __builtin_abort, __builtin_memcpy).
//! We map these to their standard library equivalents so the linker can resolve them.

use super::libc_builtin_types::libc_builtin_names;
pub(crate) use super::libc_builtin_types::{LibcPrototype, LibcType};
use crate::common::fx_hash::FxHashMap;
use crate::common::types::{CType, PtrQuals};
use std::sync::LazyLock;

/// Static mapping of __builtin_* names to their libc equivalents.
static BUILTIN_MAP: LazyLock<FxHashMap<&'static str, BuiltinInfo>> = LazyLock::new(|| {
    let mut m = FxHashMap::default();

    // Abort/exit
    // Note: __builtin_trap and __builtin_unreachable are handled directly in
    // expr_builtins.rs as distinct Trap and Unreachable terminators (both may
    // emit ud2/brk/ebreak if they survive optimization),
    // not as calls to abort(). This is critical for kernel code where abort()
    // doesn't exist.
    m.insert("__builtin_abort", BuiltinInfo::simple("abort"));
    m.insert("__builtin_exit", BuiltinInfo::simple("exit"));

    // Memory functions
    m.insert("__builtin_memcpy", BuiltinInfo::simple("memcpy"));
    m.insert("__builtin_mempcpy", BuiltinInfo::simple("mempcpy"));
    m.insert("__builtin_memmove", BuiltinInfo::simple("memmove"));
    m.insert("__builtin_memset", BuiltinInfo::simple("memset"));
    m.insert("__builtin_memcmp", BuiltinInfo::simple("memcmp"));
    m.insert("__builtin_strlen", BuiltinInfo::simple("strlen"));
    m.insert("__builtin_strcpy", BuiltinInfo::simple("strcpy"));
    m.insert("__builtin_stpcpy", BuiltinInfo::simple("stpcpy"));
    m.insert("__builtin_memset", BuiltinInfo::simple("memset"));
    m.insert("__builtin_memcmp", BuiltinInfo::simple("memcmp"));
    m.insert("__builtin_strlen", BuiltinInfo::simple("strlen"));
    m.insert("__builtin_strcpy", BuiltinInfo::simple("strcpy"));
    m.insert("__builtin_strncpy", BuiltinInfo::simple("strncpy"));
    m.insert("__builtin_strcmp", BuiltinInfo::simple("strcmp"));
    m.insert("__builtin_strncmp", BuiltinInfo::simple("strncmp"));
    m.insert("__builtin_strcat", BuiltinInfo::simple("strcat"));
    m.insert("__builtin_strchr", BuiltinInfo::simple("strchr"));
    m.insert("__builtin_strrchr", BuiltinInfo::simple("strrchr"));
    m.insert("__builtin_strstr", BuiltinInfo::simple("strstr"));
    // Used by the Linux kernel's include/linux/fortify-string.h.
    m.insert("__builtin_strncat", BuiltinInfo::simple("strncat"));
    m.insert("__builtin_memchr", BuiltinInfo::simple("memchr"));
    m.insert("__builtin_strspn", BuiltinInfo::simple("strspn"));
    m.insert("__builtin_strcspn", BuiltinInfo::simple("strcspn"));
    m.insert("__builtin_strpbrk", BuiltinInfo::simple("strpbrk"));
    m.insert("__builtin_stpncpy", BuiltinInfo::simple("stpncpy"));

    // GCC 17-git C-torture (c94b688a) compile-leg builtins.  Each alias names
    // a real glibc/libm symbol with the identical prototype, so the lowering's
    // `assume_library` contract holds and the linker resolves the symbol even
    // when the translation unit never declared the libc function.  Verified
    // against gcc-16.2 -O2 on the 8 torture sources that use them.
    for &(builtin, libc_name) in &[
        ("__builtin_bcmp", "bcmp"),
        ("__builtin_bzero", "bzero"),
        ("__builtin_strdup", "strdup"),
        ("__builtin_strndup", "strndup"),
        ("__builtin_ilogb", "ilogb"),
        ("__builtin_modf", "modf"),
        ("__builtin_modff", "modff"),
        ("__builtin_frexp", "frexp"),
        ("__builtin_frexpf", "frexpf"),
        ("__builtin_ldexp", "ldexp"),
        ("__builtin_ldexpf", "ldexpf"),
        ("__builtin_scalbn", "scalbn"),
        ("__builtin_scalbnf", "scalbnf"),
        ("__builtin_strncasecmp", "strncasecmp"),
        ("__builtin_bcopy", "bcopy"),
    ] {
        m.insert(builtin, BuiltinInfo::simple(libc_name));
    }
    // Five builtins are NOT libc aliases: their semantics or ABI do not
    // match a direct call (memcmp_eq normalises the result; stack_save/restore
    // are IR stack intrinsics; cexpi has no libc symbol; cpow bridges the
    // target complex ABI and LCCC's pointer-backed complex representation).
    m.insert(
        "__builtin_memcmp_eq",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MemcmpEq),
    );
    m.insert(
        "__builtin_stack_save",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::StackSave),
    );
    m.insert(
        "__builtin_stack_restore",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::StackRestore),
    );
    m.insert(
        "__builtin_cexpi",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Cexpi),
    );

    // Math functions
    m.insert("__builtin_abs", BuiltinInfo::simple("abs"));
    m.insert("__builtin_labs", BuiltinInfo::simple("labs"));
    m.insert("__builtin_llabs", BuiltinInfo::simple("llabs"));
    m.insert("__builtin_fabs", BuiltinInfo::simple("fabs"));
    m.insert("__builtin_fabsf", BuiltinInfo::simple("fabsf"));
    m.insert("__builtin_fabsl", BuiltinInfo::simple("fabsl"));
    m.insert("__builtin_sqrt", BuiltinInfo::simple("sqrt"));
    // C99 fused multiply-add: MUST reach the FmaScalar intrinsic for
    // single-rounding semantics (glibc math-use-builtins-fma.h).
    m.insert("__builtin_fma", BuiltinInfo::simple("fma"));
    m.insert("__builtin_fmaf", BuiltinInfo::simple("fmaf"));
    m.insert("__builtin_sqrtl", BuiltinInfo::simple("sqrtl"));
    m.insert("__builtin_sqrtf", BuiltinInfo::simple("sqrtf"));
    m.insert("__builtin_sin", BuiltinInfo::simple("sin"));
    m.insert("__builtin_sinf", BuiltinInfo::simple("sinf"));
    m.insert("__builtin_cos", BuiltinInfo::simple("cos"));
    m.insert("__builtin_cosf", BuiltinInfo::simple("cosf"));
    m.insert("__builtin_log", BuiltinInfo::simple("log"));
    m.insert("__builtin_logf", BuiltinInfo::simple("logf"));
    m.insert("__builtin_log2", BuiltinInfo::simple("log2"));
    m.insert("__builtin_log2f", BuiltinInfo::simple("log2f"));
    m.insert("__builtin_exp", BuiltinInfo::simple("exp"));
    m.insert("__builtin_expf", BuiltinInfo::simple("expf"));
    m.insert("__builtin_pow", BuiltinInfo::simple("pow"));
    m.insert("__builtin_powf", BuiltinInfo::simple("powf"));
    m.insert("__builtin_floor", BuiltinInfo::simple("floor"));
    m.insert("__builtin_floorf", BuiltinInfo::simple("floorf"));
    m.insert("__builtin_ceil", BuiltinInfo::simple("ceil"));
    m.insert("__builtin_ceilf", BuiltinInfo::simple("ceilf"));
    m.insert("__builtin_trunc", BuiltinInfo::simple("trunc"));
    m.insert("__builtin_truncf", BuiltinInfo::simple("truncf"));
    m.insert("__builtin_rint", BuiltinInfo::simple("rint"));
    m.insert("__builtin_rintf", BuiltinInfo::simple("rintf"));
    m.insert("__builtin_nearbyint", BuiltinInfo::simple("nearbyint"));
    m.insert("__builtin_nearbyintf", BuiltinInfo::simple("nearbyintf"));
    m.insert("__builtin_roundeven", BuiltinInfo::simple("roundeven"));
    m.insert("__builtin_roundevenf", BuiltinInfo::simple("roundevenf"));
    m.insert("__builtin_round", BuiltinInfo::simple("round"));
    m.insert("__builtin_roundf", BuiltinInfo::simple("roundf"));
    // The float variants of every mapped double builtin are part of the same
    // contract: GCC accepts `__builtin_<fn>f` wherever it accepts
    // `__builtin_<fn>`, so a program written against GCC may name the `f`
    // spelling in a translation unit that never included <math.h>. When the
    // spelling is absent from this table the identifier is an *implicit
    // function declaration*, which lccc emits as a call to the literal symbol
    // `__builtin_fmaxf` -- an unresolved symbol at link time, with only a
    // warning to explain it. Audited against GCC 16.2 (`scripts/
    // check_builtin_float_aliases.py` derives the class and proves it is
    // empty): fmaxf, fminf and log2f were the only three gaps, which is exactly
    // the drift this comment exists to prevent -- the long-double variants
    // (fmaxl, fminl) had been added without their float siblings.
    m.insert("__builtin_fminf", BuiltinInfo::simple("fminf"));
    m.insert("__builtin_fmaxf", BuiltinInfo::simple("fmaxf"));
    m.insert("__builtin_fmin", BuiltinInfo::simple("fmin"));
    m.insert("__builtin_fmax", BuiltinInfo::simple("fmax"));
    m.insert("__builtin_copysign", BuiltinInfo::simple("copysign"));
    m.insert("__builtin_copysignf", BuiltinInfo::simple("copysignf"));
    m.insert("__builtin_copysignl", BuiltinInfo::simple("copysignl"));
    m.insert("__builtin_nextafter", BuiltinInfo::simple("nextafter"));
    m.insert("__builtin_nextafterf", BuiltinInfo::simple("nextafterf"));
    m.insert("__builtin_nextafterl", BuiltinInfo::simple("nextafterl"));
    // Long-double (x87 80-bit) math builtins: GCC provides __builtin_<fn>l for
    // the whole C99 libm set. Each must be aliased to its libc name, otherwise
    // the literal symbol "__builtin_truncl" stays unresolved at link time.
    m.insert("__builtin_truncl", BuiltinInfo::simple("truncl"));
    m.insert("__builtin_floorl", BuiltinInfo::simple("floorl"));
    m.insert("__builtin_ceill", BuiltinInfo::simple("ceill"));
    m.insert("__builtin_rintl", BuiltinInfo::simple("rintl"));
    m.insert("__builtin_nearbyintl", BuiltinInfo::simple("nearbyintl"));
    m.insert("__builtin_roundl", BuiltinInfo::simple("roundl"));
    m.insert("__builtin_lroundl", BuiltinInfo::simple("lroundl"));
    m.insert("__builtin_llroundl", BuiltinInfo::simple("llroundl"));
    m.insert("__builtin_lrintl", BuiltinInfo::simple("lrintl"));
    m.insert("__builtin_llrintl", BuiltinInfo::simple("llrintl"));
    m.insert("__builtin_fmodl", BuiltinInfo::simple("fmodl"));
    m.insert("__builtin_remainderl", BuiltinInfo::simple("remainderl"));
    m.insert("__builtin_powl", BuiltinInfo::simple("powl"));
    m.insert("__builtin_sinl", BuiltinInfo::simple("sinl"));
    m.insert("__builtin_cosl", BuiltinInfo::simple("cosl"));
    m.insert("__builtin_tanl", BuiltinInfo::simple("tanl"));
    m.insert("__builtin_asinl", BuiltinInfo::simple("asinl"));
    m.insert("__builtin_acosl", BuiltinInfo::simple("acosl"));
    m.insert("__builtin_atanl", BuiltinInfo::simple("atanl"));
    m.insert("__builtin_atan2l", BuiltinInfo::simple("atan2l"));
    m.insert("__builtin_sinhl", BuiltinInfo::simple("sinhl"));
    m.insert("__builtin_coshl", BuiltinInfo::simple("coshl"));
    m.insert("__builtin_tanhl", BuiltinInfo::simple("tanhl"));
    m.insert("__builtin_asinhl", BuiltinInfo::simple("asinhl"));
    m.insert("__builtin_acoshl", BuiltinInfo::simple("acoshl"));
    m.insert("__builtin_atanhl", BuiltinInfo::simple("atanhl"));
    m.insert("__builtin_exp2l", BuiltinInfo::simple("exp2l"));
    m.insert("__builtin_expm1l", BuiltinInfo::simple("expm1l"));
    m.insert("__builtin_log1pl", BuiltinInfo::simple("log1pl"));
    m.insert("__builtin_log10l", BuiltinInfo::simple("log10l"));
    m.insert("__builtin_log2l", BuiltinInfo::simple("log2l"));
    m.insert("__builtin_fmaxl", BuiltinInfo::simple("fmaxl"));
    m.insert("__builtin_fminl", BuiltinInfo::simple("fminl"));
    m.insert("__builtin_fdiml", BuiltinInfo::simple("fdiml"));
    m.insert("__builtin_fmal", BuiltinInfo::simple("fmal"));
    m.insert("__builtin_hypotl", BuiltinInfo::simple("hypotl"));
    m.insert("__builtin_cbrtl", BuiltinInfo::simple("cbrtl"));
    m.insert("__builtin_frexpl", BuiltinInfo::simple("frexpl"));
    m.insert("__builtin_ldexpl", BuiltinInfo::simple("ldexpl"));
    m.insert("__builtin_scalbnl", BuiltinInfo::simple("scalbnl"));
    m.insert("__builtin_scalblnl", BuiltinInfo::simple("scalblnl"));
    m.insert("__builtin_modfl", BuiltinInfo::simple("modfl"));
    m.insert("__builtin_erfl", BuiltinInfo::simple("erfl"));
    m.insert("__builtin_erfcl", BuiltinInfo::simple("erfcl"));
    m.insert("__builtin_tgammal", BuiltinInfo::simple("tgammal"));
    m.insert("__builtin_lgammal", BuiltinInfo::simple("lgammal"));
    m.insert("__builtin_j0l", BuiltinInfo::simple("j0l"));
    m.insert("__builtin_j1l", BuiltinInfo::simple("j1l"));
    m.insert("__builtin_jnl", BuiltinInfo::simple("jnl"));
    m.insert("__builtin_y0l", BuiltinInfo::simple("y0l"));
    m.insert("__builtin_y1l", BuiltinInfo::simple("y1l"));
    m.insert("__builtin_ynl", BuiltinInfo::simple("ynl"));
    // These descriptors identify the builtin and its fallback value. The shared
    // constant evaluator parses NaN string payloads and constructs the target
    // bit pattern for both static initialization and expression lowering.
    m.insert("__builtin_nan", BuiltinInfo::constant_f64(f64::NAN));
    m.insert("__builtin_nanf", BuiltinInfo::constant_f64(f64::NAN));
    // Signaling NaNs: the bits (and payload) come from the shared folder.
    m.insert("__builtin_nans", BuiltinInfo::constant_f64(f64::NAN));
    m.insert("__builtin_nansf", BuiltinInfo::constant_f64(f64::NAN));
    m.insert("__builtin_inf", BuiltinInfo::constant_f64(f64::INFINITY));
    m.insert("__builtin_inff", BuiltinInfo::constant_f64(f64::INFINITY));
    m.insert("__builtin_infl", BuiltinInfo::constant_f64(f64::INFINITY));
    m.insert(
        "__builtin_huge_val",
        BuiltinInfo::constant_f64(f64::INFINITY),
    );
    m.insert(
        "__builtin_huge_valf",
        BuiltinInfo::constant_f64(f64::INFINITY),
    );
    m.insert(
        "__builtin_huge_vall",
        BuiltinInfo::constant_f64(f64::INFINITY),
    );
    m.insert("__builtin_nanl", BuiltinInfo::constant_f64(f64::NAN));
    m.insert("__builtin_nansl", BuiltinInfo::constant_f64(f64::NAN));
    // _Float16 / __bf16 builtins (GCC 16.2 / C23 TS 18661-3).
    for name in [
        "__builtin_inff16",
        "__builtin_huge_valf16",
        "__builtin_nanf16",
        "__builtin_nansf16",
        "__builtin_nansf16b",
        "__builtin_fabsf16",
        "__builtin_copysignf16",
        "__builtin_ceilf16",
        "__builtin_floorf16",
        "__builtin_truncf16",
        "__builtin_roundf16",
        "__builtin_roundevenf16",
        "__builtin_rintf16",
        "__builtin_nearbyintf16",
        "__builtin_sqrtf16",
        "__builtin_fmaf16",
        "__builtin_fminf16",
        "__builtin_fmaxf16",
        "__builtin_nextafterf16",
    ] {
        m.insert(name, BuiltinInfo::intrinsic(BuiltinIntrinsic::HalfFloat));
    }

    // _Float128 variants (IEEE binary128): +Inf = 0x7FFF0000...0,
    // qNaN = 0x7FFF8000...0 (big-endian byte order in the 16-byte payload).
    m.insert(
        "__builtin_huge_valf128",
        BuiltinInfo::constant_f128([0x7F, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    m.insert(
        "__builtin_inff128",
        BuiltinInfo::constant_f128([0x7F, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    m.insert(
        "__builtin_nanf128",
        BuiltinInfo::constant_f128([0x7F, 0xFF, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    m.insert(
        "__builtin_nansf128",
        BuiltinInfo::constant_f128([0x7F, 0xFF, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    );
    m.insert(
        "__builtin_copysignf128",
        BuiltinInfo::simple("__copysigntf3"),
    );
    m.insert("__builtin_fabsf128", BuiltinInfo::simple("__fabstf2"));
    // GCC's `q` spellings of the __float128 builtins (x86; <quadmath.h>
    // defines HUGE_VALQ as __builtin_huge_valq()). Without them each was an
    // implicitly declared int function: silent wrong code.
    for (q, f128) in [
        ("__builtin_huge_valq", "__builtin_huge_valf128"),
        ("__builtin_infq", "__builtin_inff128"),
        ("__builtin_nanq", "__builtin_nanf128"),
        ("__builtin_nansq", "__builtin_nansf128"),
        ("__builtin_copysignq", "__builtin_copysignf128"),
        ("__builtin_fabsq", "__builtin_fabsf128"),
    ] {
        let info = m[f128].clone();
        m.insert(q, info);
    }

    // I/O
    m.insert("__builtin_printf", BuiltinInfo::simple("printf"));
    m.insert("__builtin_fprintf", BuiltinInfo::simple("fprintf"));
    m.insert("__builtin_sprintf", BuiltinInfo::simple("sprintf"));
    m.insert("__builtin_snprintf", BuiltinInfo::simple("snprintf"));
    m.insert("__builtin_dprintf", BuiltinInfo::simple("dprintf"));
    m.insert("__builtin_puts", BuiltinInfo::simple("puts"));
    m.insert("__builtin_putchar", BuiltinInfo::simple("putchar"));

    // Allocation
    m.insert("__builtin_malloc", BuiltinInfo::simple("malloc"));
    m.insert("__builtin_calloc", BuiltinInfo::simple("calloc"));
    m.insert("__builtin_realloc", BuiltinInfo::simple("realloc"));
    m.insert("__builtin_free", BuiltinInfo::simple("free"));

    // Stack allocation - handled specially in try_lower_builtin_call as DynAlloca
    m.insert(
        "__builtin_alloca",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Alloca),
    );
    m.insert(
        "__builtin_alloca_with_align",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Alloca),
    );
    m.insert(
        "__builtin_alloca_with_align_and_max",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Alloca),
    );
    // Bare `alloca` is a builtin in GNU modes, exactly like GCC: code that
    // calls it without including <alloca.h> (30+ GCC torture execute tests)
    // must get the DynAlloca lowering, not an undefined external call.
    // A user-defined function body named `alloca` still overrides this via
    // the is_defined check in try_lower_builtin_call. glibc is unaffected
    // (<alloca.h> #defines alloca to __builtin_alloca).
    // Credit: Agent B torture triage.
    m.insert("alloca", BuiltinInfo::intrinsic(BuiltinIntrinsic::Alloca));

    // Return address / frame address / thread pointer
    m.insert(
        "__builtin_return_address",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ReturnAddress),
    );
    m.insert(
        "__builtin_frame_address",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FrameAddress),
    );
    m.insert(
        "__builtin_setjmp",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::BuiltinSetjmp),
    );
    m.insert(
        "__builtin_longjmp",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::BuiltinLongjmp),
    );
    m.insert(
        "__builtin_apply_args",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ApplyArgs),
    );
    m.insert(
        "__builtin_apply",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Apply),
    );
    m.insert(
        "__builtin_return",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::BuiltinReturn),
    );
    m.insert("__builtin_extract_return_addr", BuiltinInfo::identity());
    m.insert(
        "__builtin_thread_pointer",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ThreadPointer),
    );
    m.insert(
        "__builtin_ia32_rdtsc",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Rdtsc),
    );
    m.insert(
        "__builtin_ia32_rdtscp",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Rdtscp),
    );

    // Compiler hints (these become no-ops or identity)
    m.insert("__builtin_expect", BuiltinInfo::identity()); // returns first arg
    m.insert("__builtin_expect_with_probability", BuiltinInfo::identity());
    m.insert("__builtin_assume_aligned", BuiltinInfo::identity());

    // Type queries (compile-time constants)
    m.insert(
        "__builtin_constant_p",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ConstantP),
    );
    m.insert(
        "__builtin_object_size",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ObjectSize),
    );
    m.insert(
        "__builtin_dynamic_object_size",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ObjectSize),
    );
    m.insert(
        "__builtin_classify_type",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ClassifyType),
    );

    // The object-size checking twins (`__builtin___memcpy_chk`, glibc's
    // _FORTIFY_SOURCE) are library builtins like any other: the table of
    // prototypes below registers them, each a call of the library's
    // `__memcpy_chk` by GCC's prototype of the builtin.
    m.insert(
        "__builtin_va_arg_pack",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::VaArgPack),
    );
    m.insert(
        "__builtin_va_arg_pack_len",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::VaArgPack),
    );
    // Note: __builtin_types_compatible_p is handled as a special AST node (BuiltinTypesCompatibleP),
    // parsed directly in the parser and evaluated at compile-time in the lowerer.

    // Floating-point comparison builtins
    m.insert(
        "__builtin_isgreater",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FpCompare),
    );
    m.insert(
        "__builtin_isgreaterequal",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FpCompare),
    );
    m.insert(
        "__builtin_isless",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FpCompare),
    );
    m.insert(
        "__builtin_islessequal",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FpCompare),
    );
    m.insert(
        "__builtin_islessgreater",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FpCompare),
    );
    m.insert(
        "__builtin_isunordered",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FpCompare),
    );

    // Floating-point classification builtins
    m.insert(
        "__builtin_fpclassify",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::FpClassify),
    );
    for name in ["__builtin_isnan", "__builtin_isnanf", "__builtin_isnanl"] {
        m.insert(name, BuiltinInfo::intrinsic(BuiltinIntrinsic::IsNan));
    }
    for name in ["__builtin_isinf", "__builtin_isinff", "__builtin_isinfl"] {
        m.insert(name, BuiltinInfo::intrinsic(BuiltinIntrinsic::IsInf));
    }
    for name in [
        "__builtin_isfinite",
        "__builtin_isfinitef",
        "__builtin_isfinitel",
    ] {
        m.insert(name, BuiltinInfo::intrinsic(BuiltinIntrinsic::IsFinite));
    }
    for name in [
        "__builtin_isnormal",
        "__builtin_isnormalf",
        "__builtin_isnormall",
    ] {
        m.insert(name, BuiltinInfo::intrinsic(BuiltinIntrinsic::IsNormal));
    }
    m.insert(
        "__builtin_signbit",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SignBit),
    );
    m.insert(
        "__builtin_signbitf",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SignBit),
    );
    m.insert(
        "__builtin_signbitl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SignBit),
    );
    m.insert(
        "__builtin_isinf_sign",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::IsInfSign),
    );

    // Bit manipulation
    m.insert(
        "__builtin_clz",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Clz),
    );
    m.insert(
        "__builtin_clzl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Clz),
    );
    m.insert(
        "__builtin_clzll",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Clz),
    );
    m.insert(
        "__builtin_ctz",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Ctz),
    );
    m.insert(
        "__builtin_ctzl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Ctz),
    );
    m.insert(
        "__builtin_ctzll",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Ctz),
    );
    m.insert(
        "__builtin_popcount",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Popcount),
    );
    m.insert(
        "__builtin_popcountl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Popcount),
    );
    m.insert(
        "__builtin_popcountll",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Popcount),
    );
    m.insert(
        "__builtin_bswap16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Bswap),
    );
    m.insert(
        "__builtin_bswap32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Bswap),
    );
    m.insert(
        "__builtin_bswap64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Bswap),
    );
    m.insert(
        "__builtin_ffs",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Ffs),
    );
    m.insert(
        "__builtin_ffsl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Ffs),
    );
    m.insert(
        "__builtin_ffsll",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Ffs),
    );
    m.insert(
        "__builtin_parity",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Parity),
    );
    m.insert(
        "__builtin_parityl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Parity),
    );
    m.insert(
        "__builtin_parityll",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Parity),
    );
    m.insert(
        "__builtin_clrsb",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Clrsb),
    );
    m.insert(
        "__builtin_clrsbl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Clrsb),
    );
    m.insert(
        "__builtin_clrsbll",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Clrsb),
    );

    // Overflow-checking arithmetic builtins
    // Generic (type-deduced from arguments):
    m.insert(
        "__builtin_add_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflow),
    );
    m.insert(
        "__builtin_sub_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflow),
    );
    m.insert(
        "__builtin_mul_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflow),
    );
    // Signed int variants:
    m.insert(
        "__builtin_sadd_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflow),
    );
    m.insert(
        "__builtin_saddl_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflow),
    );
    m.insert(
        "__builtin_saddll_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflow),
    );
    m.insert(
        "__builtin_ssub_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflow),
    );
    m.insert(
        "__builtin_ssubl_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflow),
    );
    m.insert(
        "__builtin_ssubll_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflow),
    );
    m.insert(
        "__builtin_smul_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflow),
    );
    m.insert(
        "__builtin_smull_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflow),
    );
    m.insert(
        "__builtin_smulll_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflow),
    );
    // Unsigned int variants:
    m.insert(
        "__builtin_uadd_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflow),
    );
    m.insert(
        "__builtin_uaddl_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflow),
    );
    m.insert(
        "__builtin_uaddll_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflow),
    );
    m.insert(
        "__builtin_usub_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflow),
    );
    m.insert(
        "__builtin_usubl_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflow),
    );
    m.insert(
        "__builtin_usubll_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflow),
    );
    m.insert(
        "__builtin_umul_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflow),
    );
    m.insert(
        "__builtin_umull_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflow),
    );
    m.insert(
        "__builtin_umulll_overflow",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflow),
    );

    // Overflow-checking predicate builtins (GCC 7+):
    // __builtin_{add,sub,mul}_overflow_p(a, b, (T)0) -> 1 if op overflows type T
    // These are like the non-_p variants but don't store a result.
    m.insert(
        "__builtin_add_overflow_p",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AddOverflowP),
    );
    m.insert(
        "__builtin_sub_overflow_p",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SubOverflowP),
    );
    m.insert(
        "__builtin_mul_overflow_p",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::MulOverflowP),
    );

    // Atomics (map to libc atomic helpers for now)
    m.insert(
        "__sync_synchronize",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Fence),
    );

    // Complex number functions (C99 <complex.h>)
    m.insert(
        "creal",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexReal),
    );
    m.insert(
        "crealf",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexReal),
    );
    m.insert(
        "creall",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexReal),
    );
    m.insert(
        "cimag",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexImag),
    );
    m.insert(
        "cimagf",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexImag),
    );
    m.insert(
        "cimagl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexImag),
    );
    m.insert(
        "__builtin_creal",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexReal),
    );
    m.insert(
        "__builtin_crealf",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexReal),
    );
    m.insert(
        "__builtin_creall",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexReal),
    );
    m.insert(
        "__builtin_cimag",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexImag),
    );
    m.insert(
        "__builtin_cimagf",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexImag),
    );
    m.insert(
        "__builtin_cimagl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexImag),
    );
    m.insert(
        "conj",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexConj),
    );
    m.insert(
        "conjf",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexConj),
    );
    m.insert(
        "conjl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexConj),
    );
    m.insert(
        "__builtin_conj",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexConj),
    );
    m.insert(
        "__builtin_conjf",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexConj),
    );
    m.insert(
        "__builtin_conjl",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexConj),
    );

    // Complex construction
    m.insert(
        "__builtin_complex",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ComplexConstruct),
    );

    // Variadic argument builtins - these are handled specially in IR lowering
    // (expr.rs try_lower_builtin_call), but must be registered here so sema
    // does not emit "implicit declaration" warnings. Those warnings break
    // configure scripts that check stderr for errors (e.g., zlib).
    m.insert(
        "__builtin_va_start",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::VaStart),
    );
    for (name, intrinsic) in [
        ("__builtin_ms_va_start", BuiltinIntrinsic::VaStart),
        ("__builtin_ms_va_end", BuiltinIntrinsic::VaEnd),
        ("__builtin_ms_va_copy", BuiltinIntrinsic::VaCopy),
    ] {
        m.insert(name, BuiltinInfo::intrinsic(intrinsic));
    }
    m.insert(
        "__builtin_va_end",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::VaEnd),
    );
    m.insert(
        "__builtin_va_copy",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::VaCopy),
    );

    // Prefetch (no-op, handled separately in lowering)
    m.insert(
        "__builtin_prefetch",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Nop),
    );
    // What `_mm_prefetch` is in <xmmintrin.h>; lowered beside the generic one.
    m.insert(
        "__builtin_ia32_prefetch",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Nop),
    );

    // CPU feature detection builtins
    // __builtin_cpu_init() initializes CPU feature detection; on glibc systems
    // this is automatic, so we emit it as a no-op.
    m.insert(
        "__builtin_cpu_init",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::CpuInit),
    );
    // __builtin_cpu_supports("feature") returns nonzero if the CPU supports
    // the named feature, at run time, through lccc's own libgcc-compatible
    // `__cpu_model` probe (`common::cpu_probe`, AUD-CPU-1) — the target's own
    // feature set never turns the answer into a constant, which is what GCC,
    // Clang and ICX do and what runtime-dispatch code (zlib-ng, zstd, OpenSSL)
    // depends on.  A name from the x86 set on a non-x86 target is diagnosed.
    // See `tests/regression/check_cpu_supports_runtime.sh`.
    m.insert(
        "__builtin_cpu_supports",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::CpuSupports),
    );
    // __builtin_cpu_is("cpu") returns nonzero if the CPU executing the program
    // is the named vendor, family or model: one comparison against libgcc's
    // `__cpu_model`, the ABI GCC lowers to (`common::cpu_is_table`).
    m.insert(
        "__builtin_cpu_is",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::CpuIs),
    );

    // Cache flush - maps to __clear_cache runtime function (provided by libgcc/glibc).
    // On x86 this is a no-op (cache coherent), on ARM/RISC-V it flushes icache.
    m.insert(
        "__builtin___clear_cache",
        BuiltinInfo::simple("__clear_cache"),
    );

    // Vector construction builtins used by SSE header wrapper functions.
    // The actual _mm_set1_* calls are intercepted as direct builtins, but the
    // function bodies in emmintrin.h still reference these, so register as Nop
    // to avoid linker errors from the compiled (but never called) wrappers.
    m.insert(
        "__builtin_ia32_vec_init_v16qi",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Nop),
    );
    m.insert(
        "__builtin_ia32_vec_init_v4si",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Nop),
    );
    m.insert(
        "__builtin_ia32_vec_init_v8hi",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Nop),
    );

    // x86 SSE/SSE2/SSE4.2 intrinsic builtins (__builtin_ia32_* names)
    m.insert(
        "__builtin_ia32_lfence",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Lfence),
    );
    m.insert(
        "__builtin_ia32_mfence",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Mfence),
    );
    m.insert(
        "__builtin_ia32_sfence",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sfence),
    );
    m.insert(
        "__builtin_ia32_clflush",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Clflush),
    );
    m.insert(
        "__builtin_ia32_pause",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pause),
    );
    m.insert(
        "__builtin_ia32_movnti",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movnti),
    );
    m.insert(
        "__builtin_ia32_movnti64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movnti64),
    );
    m.insert(
        "__builtin_ia32_movntq",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntq),
    );
    m.insert(
        "__builtin_ia32_movntdq",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntdq),
    );
    m.insert(
        "__builtin_ia32_movntpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntpd),
    );
    m.insert(
        "__builtin_ia32_movntps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntps),
    );
    m.insert(
        "__builtin_ia32_movntdq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntdq256),
    );
    m.insert(
        "__builtin_ia32_movntpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntpd256),
    );
    m.insert(
        "__builtin_ia32_movntps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntps256),
    );
    m.insert(
        "__builtin_ia32_movntdqa",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntdqa128),
    );
    m.insert(
        "__builtin_ia32_movntdqa256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntdqa256),
    );
    m.insert(
        "__builtin_ia32_maskloadps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadPs128),
    );
    m.insert(
        "__builtin_ia32_maskloadpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadPd128),
    );
    m.insert(
        "__builtin_ia32_maskloadd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadD128),
    );
    m.insert(
        "__builtin_ia32_maskloadq",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadQ128),
    );
    m.insert(
        "__builtin_ia32_maskloadps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadPs256),
    );
    m.insert(
        "__builtin_ia32_maskloadpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadPd256),
    );
    m.insert(
        "__builtin_ia32_maskloadd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadD256),
    );
    m.insert(
        "__builtin_ia32_maskloadq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskLoadQ256),
    );
    m.insert(
        "__builtin_ia32_maskstoreps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStorePs128),
    );
    m.insert(
        "__builtin_ia32_maskstorepd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStorePd128),
    );
    m.insert(
        "__builtin_ia32_maskstored",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStoreD128),
    );
    m.insert(
        "__builtin_ia32_maskstoreq",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStoreQ128),
    );
    m.insert(
        "__builtin_ia32_maskstoreps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStorePs256),
    );
    m.insert(
        "__builtin_ia32_maskstorepd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStorePd256),
    );
    m.insert(
        "__builtin_ia32_maskstored256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStoreD256),
    );
    m.insert(
        "__builtin_ia32_maskstoreq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaskStoreQ256),
    );
    m.insert(
        "__builtin_ia32_loaddqu",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loaddqu),
    );
    m.insert(
        "__builtin_ia32_storedqu",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storedqu),
    );
    m.insert(
        "__builtin_ia32_pcmpeqb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqb128),
    );
    m.insert(
        "__builtin_ia32_pcmpeqd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqd128),
    );
    m.insert(
        "__builtin_ia32_psubusb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubusb128),
    );
    m.insert(
        "__builtin_ia32_psubsb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubsb128),
    );
    m.insert(
        "__builtin_ia32_por128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Por128),
    );
    m.insert(
        "__builtin_ia32_pand128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pand128),
    );
    m.insert(
        "__builtin_ia32_pxor128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pxor128),
    );
    m.insert(
        "__builtin_ia32_pmovmskb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovmskb128),
    );
    m.insert(
        "__builtin_ia32_set1_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Set1Epi8),
    );
    m.insert(
        "__builtin_ia32_set1_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Set1Epi32),
    );
    // Generic SIMD intrinsic family (op encoded in the name):
    // __lccc_simd{128|256|512}_{i|ps|pd}_{mnemonic}
    m.insert(
        "__lccc_simd128_i",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd128_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd128_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd256_i",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd256_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd256_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd512_i",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd512_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__lccc_simd512_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::LcccSimd),
    );
    m.insert(
        "__builtin_ia32_crc32qi",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_8),
    );
    m.insert(
        "__builtin_ia32_crc32hi",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_16),
    );
    m.insert(
        "__builtin_ia32_crc32si",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_32),
    );
    m.insert(
        "__builtin_ia32_crc32di",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_64),
    );
    // BMI2 BZHI (GCC's names; `_bzhi_u32`/`_bzhi_u64` in bmi2intrin.h).
    m.insert(
        "__builtin_ia32_bzhi_si",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Bzhi32),
    );
    m.insert(
        "__builtin_ia32_bzhi_di",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Bzhi64),
    );
    // BMI2 PDEP/PEXT (GCC's names; `_pdep_u32` and friends).
    m.insert(
        "__builtin_ia32_pdep_si",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pdep32),
    );
    m.insert(
        "__builtin_ia32_pdep_di",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pdep64),
    );
    m.insert(
        "__builtin_ia32_pext_si",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pext32),
    );
    m.insert(
        "__builtin_ia32_pext_di",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pext64),
    );

    // x86 AES-NI builtins
    m.insert(
        "__builtin_ia32_aesenc128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenc128),
    );
    m.insert(
        "__builtin_ia32_aesenclast128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenclast128),
    );
    m.insert(
        "__builtin_ia32_aesdec128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdec128),
    );
    m.insert(
        "__builtin_ia32_aesdeclast128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdeclast128),
    );
    m.insert(
        "__builtin_ia32_aesimc128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesimc128),
    );
    m.insert(
        "__builtin_ia32_aeskeygenassist128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aeskeygenassist128),
    );
    // x86 SHA-NI (GCC 16.2 spellings, from i386-builtin.def)
    m.insert(
        "__builtin_ia32_sha1rnds4",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha1rnds4128),
    );
    // The public SHA-1 round name carries the immediate check (see
    // `x86_immediate`), so a bad immediate is reported against
    // `_mm_sha1rnds4_epu32`, as GCC 16.2 does, not the internal builtin.
    m.insert(
        "_mm_sha1rnds4_epu32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha1rnds4128),
    );
    m.insert(
        "__builtin_ia32_sha1nexte",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha1nexte128),
    );
    m.insert(
        "__builtin_ia32_sha1msg1",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha1msg1128),
    );
    m.insert(
        "__builtin_ia32_sha1msg2",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha1msg2128),
    );
    m.insert(
        "__builtin_ia32_sha256rnds2",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha256rnds2128),
    );
    m.insert(
        "__builtin_ia32_sha256msg1",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha256msg1128),
    );
    m.insert(
        "__builtin_ia32_sha256msg2",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha256msg2128),
    );
    // The public `_mm_sha256*_epu32` names are compiler-known, as the SHA-1
    // round name and the SHA-512 names are, so the value reaches the SHA op
    // without the header wrapper in between.
    m.insert(
        "_mm_sha256msg1_epu32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha256msg1128),
    );
    m.insert(
        "_mm_sha256msg2_epu32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha256msg2128),
    );
    m.insert(
        "_mm_sha256rnds2_epu32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha256rnds2128),
    );
    // x86 CLMUL
    m.insert(
        "__builtin_ia32_pclmulqdq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pclmulqdq128),
    );
    // x86 SSE2 shift/shuffle builtins
    m.insert(
        "__builtin_ia32_pslldqi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslldqi128),
    );
    m.insert(
        "__builtin_ia32_psrldqi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrldqi128),
    );
    m.insert(
        "__builtin_ia32_psllqi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllqi128),
    );
    m.insert(
        "__builtin_ia32_psrlqi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlqi128),
    );
    m.insert(
        "__builtin_ia32_pshufd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufd128),
    );
    m.insert(
        "__builtin_ia32_loadldi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loadldi128),
    );

    // Direct _mm_* function name mappings (bypass wrapper functions, avoid ABI issues)
    m.insert(
        "_mm_loadu_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loaddqu),
    );
    m.insert(
        "_mm_load_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loaddqu),
    );
    m.insert(
        "_mm_storeu_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storedqu),
    );
    m.insert(
        "_mm_store_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storedqu),
    );
    // The packed SINGLE/DOUBLE load and store wrappers take the same route.
    // Their header bodies are `return *(__m128d_u const *)__p;` and
    // `*(__m128d_u *)__p = __a;` -- a 16-byte aggregate copy through a
    // different (align-1) struct type.  Measured on the SSE2 codegen matrix,
    // that copy is not free: the store lowers to `Memcpy` instead of a vector
    // store, so the loop body keeps a stack slot, a spilled induction
    // variable and a redundant reload (`_mm_and_pd` over a 16-byte buffer:
    // 31 instructions against 14 for the identical integer-domain
    // `_mm_and_si128`, and 23 against 11 for a pure load+store copy).  Naming
    // them here makes them the same pointer-based intrinsics, with the same
    // XMM-register caching and the same `movdqu` emission.
    m.insert(
        "_mm_loadu_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86LoadPs),
    );
    m.insert(
        "_mm_load_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86LoadPs),
    );
    m.insert(
        "_mm_storeu_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86StorePs),
    );
    m.insert(
        "_mm_store_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86StorePs),
    );
    m.insert(
        "_mm_loadu_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loaddqu),
    );
    m.insert(
        "_mm_load_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loaddqu),
    );
    m.insert(
        "_mm_storeu_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storedqu),
    );
    m.insert(
        "_mm_store_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storedqu),
    );
    m.insert(
        "_mm_set1_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Set1Epi8),
    );
    m.insert(
        "_mm_set1_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Set1Epi32),
    );
    // _mm_setzero_si128 is handled by its header inline function (returns compound literal)
    // Do NOT map it here -- it takes 0 args, unlike Set1Epi8 which takes 1.
    m.insert(
        "_mm_cmpeq_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqb128),
    );
    m.insert(
        "_mm_cmpeq_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqd128),
    );
    m.insert(
        "_mm_subs_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubusb128),
    );
    m.insert(
        "_mm_subs_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubsb128),
    );
    m.insert(
        "_mm_or_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Por128),
    );
    m.insert(
        "_mm_and_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pand128),
    );
    m.insert(
        "_mm_xor_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pxor128),
    );
    // Float SSE ops: the bundled headers implement these via scalar
    // __builtin_memcpy fallbacks; mapping them to real intrinsics lets the
    // backend emit xorps/pxor etc. instead of ~6 instructions + a libc call.
    m.insert(
        "_mm_xor_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86XorPs),
    );
    m.insert(
        "_mm_xor_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86XorPd),
    );
    m.insert(
        "_mm_and_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndPs),
    );
    m.insert(
        "_mm_and_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndPd),
    );
    m.insert(
        "_mm_or_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86OrPs),
    );
    m.insert(
        "_mm_or_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86OrPd),
    );
    m.insert(
        "_mm_add_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPs),
    );
    m.insert(
        "_mm_sub_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPs),
    );
    m.insert(
        "_mm_mul_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPs),
    );
    m.insert(
        "_mm_mul_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPd),
    );
    // Scalar (low-lane) float ops.  The header bodies mutate one lane of the
    // struct and return it, which costs an extract, a scalar op and a rebuild
    // of the 16-byte aggregate (64 instructions per row in the SSE2 matrix
    // against 6 for the packed form).  Interception takes priority over the
    // header definition for `_mm_*` names, so these map straight to the
    // instruction.
    m.insert(
        "_mm_add_sd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddSd),
    );
    m.insert(
        "_mm_sub_sd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubSd),
    );
    m.insert(
        "_mm_mul_sd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulSd),
    );
    m.insert(
        "_mm_div_sd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86DivSd),
    );
    m.insert(
        "_mm_min_sd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MinSd),
    );
    m.insert(
        "_mm_max_sd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaxSd),
    );
    m.insert(
        "_mm_sqrt_sd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SqrtSd),
    );
    m.insert(
        "_mm_add_ss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddSs),
    );
    m.insert(
        "_mm_sub_ss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubSs),
    );
    m.insert(
        "_mm_mul_ss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulSs),
    );
    m.insert(
        "_mm_div_ss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86DivSs),
    );
    m.insert(
        "_mm_min_ss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MinSs),
    );
    m.insert(
        "_mm_max_ss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaxSs),
    );
    m.insert(
        "_mm_sqrt_ss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SqrtSs),
    );
    m.insert(
        "_mm_mul_epu32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulEpu32),
    );
    m.insert(
        "_mm_mul_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulEpi32),
    );
    m.insert(
        "__builtin_ia32_pmulld128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulloEpi32),
    );
    m.insert(
        "_mm_mullo_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulloEpi32),
    );
    m.insert(
        "_mm_add_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPd),
    );
    m.insert(
        "_mm_sub_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPd),
    );
    // Free 128-bit reinterpret casts: _mm_castsi128_ps, _mm_castps_si128, ...
    // GCC/ICC lower these to nothing; the bundled header routes them through
    // __builtin_memcpy. Recognize them so they become pass-throughs.
    m.insert(
        "_mm_castsi128_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castps_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castsi128_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castpd_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castps_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castpd_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castsi64_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castps_si64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castsi64_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castpd_si64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castsi128_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castpd_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_castps_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CastReinterpret),
    );
    m.insert(
        "_mm_movemask_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovmskb128),
    );
    m.insert(
        "_mm_stream_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntdq),
    );
    m.insert(
        "_mm_stream_si64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movnti64),
    );
    m.insert(
        "_mm_stream_pi",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntq),
    );
    m.insert(
        "_mm_stream_si32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movnti),
    );
    m.insert(
        "_mm_stream_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntpd),
    );
    m.insert(
        "_mm_stream_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Movntps),
    );
    m.insert(
        "_mm_lfence",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Lfence),
    );
    m.insert(
        "_mm_mfence",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Mfence),
    );
    m.insert(
        "_mm_sfence",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sfence),
    );
    m.insert(
        "_mm_clflush",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Clflush),
    );
    m.insert(
        "_mm_pause",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pause),
    );
    m.insert(
        "_mm256_zeroupper",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vzeroupper),
    );
    m.insert(
        "_mm_crc32_u8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_8),
    );
    m.insert(
        "_mm_crc32_u16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_16),
    );
    m.insert(
        "_mm_crc32_u32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_32),
    );
    m.insert(
        "_mm_crc32_u64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Crc32_64),
    );
    // Direct _mm_* AES-NI/CLMUL/shift mappings
    m.insert(
        "_mm_aesenc_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenc128),
    );
    m.insert(
        "_mm_aesenclast_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenclast128),
    );
    m.insert(
        "_mm_aesdec_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdec128),
    );
    m.insert(
        "_mm_aesdeclast_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdeclast128),
    );
    m.insert(
        "_mm_aesimc_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesimc128),
    );
    m.insert(
        "_mm_aeskeygenassist_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aeskeygenassist128),
    );
    m.insert(
        "_mm_clmulepi64_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pclmulqdq128),
    );
    m.insert(
        "_mm_slli_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslldqi128),
    );
    m.insert(
        "_mm_srli_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrldqi128),
    );
    m.insert(
        "_mm_slli_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllqi128),
    );
    m.insert(
        "_mm_srli_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlqi128),
    );
    m.insert(
        "_mm_shuffle_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufd128),
    );
    m.insert(
        "_mm_loadl_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loadldi128),
    );

    // New SSE2 packed 16-bit _mm_* mappings
    m.insert(
        "_mm_add_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddw128),
    );
    m.insert(
        "_mm_sub_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubw128),
    );
    m.insert(
        "_mm_mulhi_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhw128),
    );
    m.insert(
        "_mm_madd_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddwd128),
    );
    m.insert(
        "_mm_cmpgt_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtw128),
    );
    m.insert(
        "_mm_cmpgt_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtb128),
    );
    m.insert(
        "_mm_slli_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllwi128),
    );
    m.insert(
        "_mm_srli_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlwi128),
    );
    m.insert(
        "_mm_srai_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrawi128),
    );
    m.insert(
        "_mm_srai_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psradi128),
    );
    m.insert(
        "_mm_slli_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslldi128),
    );
    m.insert(
        "_mm_srli_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrldi128),
    );
    // New SSE2 packed 32-bit _mm_* mappings
    m.insert(
        "_mm_add_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddd128),
    );
    m.insert(
        "_mm_sub_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubd128),
    );
    // New SSE2 pack/unpack _mm_* mappings
    m.insert(
        "_mm_packs_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packssdw128),
    );
    m.insert(
        "_mm_packs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packsswb128),
    );
    m.insert(
        "_mm_packus_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packuswb128),
    );
    m.insert(
        "_mm_unpacklo_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklbw128),
    );
    m.insert(
        "_mm_unpackhi_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhbw128),
    );
    m.insert(
        "_mm_unpacklo_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklwd128),
    );
    m.insert(
        "_mm_unpackhi_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhwd128),
    );
    // New SSE2 set/insert/extract/convert _mm_* mappings
    m.insert(
        "_mm_set1_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Set1Epi16),
    );
    m.insert(
        "_mm_insert_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrw128),
    );
    m.insert(
        "_mm_extract_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrw128),
    );
    m.insert(
        "_mm_storel_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storeldi128),
    );
    m.insert(
        "_mm_cvtsi128_si32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsi128Si32),
    );
    m.insert(
        "_mm_cvtsi32_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsi32Si128),
    );
    m.insert(
        "_mm_cvtsi128_si64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsi128Si64),
    );
    m.insert(
        "_mm_cvtsi128_si64x",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsi128Si64),
    );
    m.insert(
        "_mm_shufflelo_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshuflw128),
    );
    m.insert(
        "_mm_shufflehi_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufhw128),
    );
    // SSE4.1 _mm_* direct name mappings
    m.insert(
        "_mm_insert_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrd128),
    );
    m.insert(
        "_mm_extract_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrd128),
    );
    m.insert(
        "_mm_insert_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrb128),
    );
    m.insert(
        "_mm_extract_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrb128),
    );
    m.insert(
        "_mm_insert_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrq128),
    );
    m.insert(
        "_mm_extract_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrq128),
    );

    // New SSE2/SSSE3/SSE4.1 _mm_* mappings
    m.insert(
        "_mm_add_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddb128),
    );
    m.insert(
        "_mm_sub_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubb128),
    );
    m.insert(
        "_mm_subs_epu16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubusw128),
    );
    m.insert(
        "_mm_sad_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psadbw128),
    );
    m.insert(
        "_mm_mullo_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmullw128),
    );
    m.insert(
        "_mm_maddubs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddubsw128),
    );
    m.insert(
        "_mm_hadd_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddw128),
    );
    m.insert(
        "_mm_hadd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddd128),
    );
    m.insert(
        "_mm_shuffle_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufb128),
    );
    m.insert(
        "_mm_abs_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsb128),
    );
    m.insert(
        "_mm_abs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsw128),
    );
    m.insert(
        "_mm_abs_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsd128),
    );
    m.insert(
        "_mm_alignr_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Palignr128),
    );
    m.insert(
        "_mm_max_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxub128),
    );
    m.insert(
        "_mm_min_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminub128),
    );
    m.insert(
        "_mm_blendv_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pblendvb128),
    );
    m.insert(
        "_mm_blend_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pblendw128),
    );
    m.insert(
        "__builtin_ia32_pblendw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pblendw128),
    );
    m.insert(
        "_mm_cvtepu8_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovzxbw128),
    );
    m.insert(
        "_mm_cvtepu16_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovzxwd128),
    );
    m.insert(
        "_mm_sll_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllw128),
    );
    m.insert(
        "_mm_srl_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlw128),
    );
    m.insert(
        "_mm_sll_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslld128),
    );
    m.insert(
        "_mm_sll_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllq128),
    );
    m.insert(
        "_mm_srl_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrld128),
    );
    m.insert(
        "_mm_srl_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlq128),
    );
    m.insert(
        "_mm_sra_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psraw128),
    );
    m.insert(
        "_mm_sra_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrad128),
    );
    // __builtin_ia32_* names for new ops
    // GCC vector-extension FP min/max: used by kernel code that cannot
    // include userspace intrin headers (the NAP cpuidle governor's
    // kernel_fpu_begin() translation units operate on
    // `float __attribute__((vector_size(16)))` directly).
    m.insert(
        "__builtin_ia32_maxps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaxPs128),
    );
    m.insert(
        "__builtin_ia32_minps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MinPs128),
    );
    // Raw GCC builtins used by the NAP governor's SSE2/AVX2 NN kernels.
    m.insert(
        "__builtin_ia32_shufps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86ShufPsValue),
    );
    // glibc sysdeps/x86/fpu/sincosf_poly.h: v4sf = __builtin_ia32_cvtpd2ps(v2df).
    m.insert(
        "__builtin_ia32_cvtpd2ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CvtPd2PsValue),
    );
    m.insert(
        "__builtin_shufflevector",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ShuffleVector),
    );
    m.insert(
        "__builtin_shuffle",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::Shuffle),
    );
    m.insert(
        "__builtin_ia32_maxps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaxPs256V),
    );
    m.insert(
        "__builtin_ia32_minps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MinPs256V),
    );
    m.insert(
        "__builtin_ia32_andps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndPs256V),
    );
    m.insert(
        "__builtin_ia32_orps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86OrPs256V),
    );
    m.insert(
        "__builtin_ia32_xorps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86XorPs256V),
    );
    m.insert(
        "__builtin_ia32_andnps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndNotPs256V),
    );
    m.insert(
        "__builtin_ia32_andpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndPd256V),
    );
    m.insert(
        "__builtin_ia32_orpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86OrPd256V),
    );
    m.insert(
        "__builtin_ia32_xorpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86XorPd256V),
    );
    m.insert(
        "__builtin_ia32_andnpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndNotPd256V),
    );
    m.insert(
        "__builtin_ia32_cmpps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CmpPs256V),
    );
    m.insert(
        "__builtin_ia32_vextractf128_ps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vextractf128V),
    );
    m.insert(
        "__builtin_ia32_vextractf128_pd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vextractf128V),
    );
    m.insert(
        "__builtin_ia32_vextractf128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vextractf128V),
    );
    m.insert(
        "__builtin_ia32_vinsertf128_ps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vinsertf128),
    );
    m.insert(
        "__builtin_ia32_vinsertf128_pd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vinsertf128),
    );
    m.insert(
        "__builtin_ia32_vinsertf128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vinsertf128),
    );
    m.insert(
        "__builtin_ia32_vzeroupper",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vzeroupper),
    );
    m.insert(
        "__builtin_ia32_paddb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddb128),
    );
    m.insert(
        "__builtin_ia32_psubb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubb128),
    );
    m.insert(
        "__builtin_ia32_psubusw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubusw128),
    );
    m.insert(
        "__builtin_ia32_psadbw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psadbw128),
    );
    m.insert(
        "__builtin_ia32_pmullw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmullw128),
    );
    m.insert(
        "__builtin_ia32_pmaddubsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddubsw128),
    );
    m.insert(
        "__builtin_ia32_phaddw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddw128),
    );
    m.insert(
        "_mm_hsub_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubw128),
    );
    m.insert(
        "__builtin_ia32_phsubw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubw128),
    );
    m.insert(
        "_mm_hsub_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubd128),
    );
    m.insert(
        "__builtin_ia32_phsubd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubd128),
    );
    m.insert(
        "_mm_hadds_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddsw128),
    );
    m.insert(
        "__builtin_ia32_phaddsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddsw128),
    );
    m.insert(
        "_mm_hsubs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubsw128),
    );
    m.insert(
        "__builtin_ia32_phsubsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubsw128),
    );
    m.insert(
        "_mm_sign_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psignb128),
    );
    m.insert(
        "__builtin_ia32_psignb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psignb128),
    );
    m.insert(
        "_mm_sign_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psignw128),
    );
    m.insert(
        "__builtin_ia32_psignw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psignw128),
    );
    m.insert(
        "_mm_sign_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psignd128),
    );
    m.insert(
        "__builtin_ia32_psignd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psignd128),
    );
    m.insert(
        "_mm_mulhrs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhrsw128),
    );
    m.insert(
        "__builtin_ia32_pmulhrsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhrsw128),
    );
    m.insert(
        "__builtin_ia32_phaddd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddd128),
    );
    m.insert(
        "__builtin_ia32_pshufb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufb128),
    );
    m.insert(
        "__builtin_ia32_pabsb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsb128),
    );
    m.insert(
        "__builtin_ia32_pabsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsw128),
    );
    m.insert(
        "__builtin_ia32_pabsd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsd128),
    );
    m.insert(
        "__builtin_ia32_palignr128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Palignr128),
    );
    m.insert(
        "__builtin_ia32_pmaxub128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxub128),
    );
    m.insert(
        "__builtin_ia32_pminub128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminub128),
    );
    m.insert(
        "__builtin_ia32_pblendvb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pblendvb128),
    );
    m.insert(
        "__builtin_ia32_pmovzxbw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovzxbw128),
    );
    m.insert(
        "__builtin_ia32_pmovzxwd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovzxwd128),
    );
    // AVX2 256-bit _mm256_* mappings
    m.insert(
        "_mm256_loadu_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loadu256),
    );
    m.insert(
        "_mm256_storeu_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storeu256),
    );
    m.insert(
        "_mm256_load_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Load256),
    );
    m.insert(
        "_mm256_store_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Store256),
    );
    m.insert(
        "_mm256_add_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddb256),
    );
    m.insert(
        "_mm256_add_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddw256),
    );
    m.insert(
        "_mm256_add_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddd256),
    );
    m.insert(
        "_mm256_sub_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubb256),
    );
    m.insert(
        "_mm256_sub_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubw256),
    );
    m.insert(
        "_mm256_subs_epu16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubusw256),
    );
    m.insert(
        "_mm256_sad_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psadbw256),
    );
    m.insert(
        "_mm256_maddubs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddubsw256),
    );
    m.insert(
        "_mm256_madd_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddwd256),
    );
    m.insert(
        "_mm256_cmpeq_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqb256),
    );
    m.insert(
        "_mm256_cmpgt_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtb256),
    );
    m.insert(
        "_mm256_movemask_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovmskb256),
    );
    m.insert(
        "_mm256_shuffle_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufb256),
    );
    m.insert(
        "_mm256_abs_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsb256),
    );
    m.insert(
        "_mm256_abs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsw256),
    );
    m.insert(
        "_mm256_max_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxub256),
    );
    m.insert(
        "_mm256_min_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminub256),
    );
    m.insert(
        "_mm256_xor_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pxor256),
    );
    m.insert(
        "_mm256_or_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Por256),
    );
    m.insert(
        "_mm256_and_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pand256),
    );
    m.insert(
        "_mm256_slli_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllidi256),
    );
    m.insert(
        "_mm256_srli_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlidi256),
    );
    m.insert(
        "_mm256_slli_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllwi256),
    );
    m.insert(
        "_mm256_srli_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlwi256),
    );
    m.insert(
        "_mm256_broadcastsi128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Broadcast128to256),
    );
    m.insert(
        "_mm256_zextsi128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Zext128to256),
    );
    m.insert(
        "_mm256_castsi256_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cast256to128),
    );
    m.insert(
        "_mm256_inserti128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Insert128to256),
    );
    m.insert(
        "__builtin_ia32_insert128i256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Insert128to256),
    );
    m.insert(
        "_mm256_set1_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi8_256),
    );
    m.insert(
        "_mm256_set1_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi16_256),
    );
    m.insert(
        "_mm256_set1_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi32_256),
    );
    m.insert(
        "_mm256_set1_epi64x",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi64x256),
    );
    m.insert(
        "_mm256_permutevar8x32_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Permutevar8x32),
    );
    // __builtin_ia32_* names for AVX2
    m.insert(
        "__builtin_ia32_loaddqu256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loadu256),
    );
    m.insert(
        "__builtin_ia32_storedqu256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storeu256),
    );
    // Float/double spellings of the 256-bit unaligned store.  The IR side
    // (`X86StoreuPs256`/`X86StoreuPd256`) already existed and was reachable
    // only through the `_mm256_storeu_ps`/`_pd` names -- which the bundled
    // header defines as lane loops, so the builtins were dead and the loop was
    // what user code got.  gcc-16 accepts both builtin names.
    m.insert(
        "__builtin_ia32_storeups256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86StoreuPs256),
    );
    m.insert(
        "__builtin_ia32_storeupd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86StoreuPd256),
    );
    m.insert(
        "__builtin_ia32_paddb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddb256),
    );
    m.insert(
        "__builtin_ia32_paddw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddw256),
    );
    m.insert(
        "__builtin_ia32_paddd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddd256),
    );
    m.insert(
        "__builtin_ia32_psubb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubb256),
    );
    m.insert(
        "__builtin_ia32_psubw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubw256),
    );
    m.insert(
        "__builtin_ia32_psubusw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubusw256),
    );
    m.insert(
        "__builtin_ia32_psadbw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psadbw256),
    );
    m.insert(
        "__builtin_ia32_pmaddubsw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddubsw256),
    );
    m.insert(
        "__builtin_ia32_pmaddwd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddwd256),
    );
    m.insert(
        "__builtin_ia32_pcmpeqb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqb256),
    );
    m.insert(
        "__builtin_ia32_pmovmskb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovmskb256),
    );
    m.insert(
        "__builtin_ia32_pshufb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufb256),
    );
    m.insert(
        "__builtin_ia32_pabsb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsb256),
    );
    m.insert(
        "__builtin_ia32_pabsw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsw256),
    );
    m.insert(
        "__builtin_ia32_pmaxub256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxub256),
    );
    m.insert(
        "__builtin_ia32_pminub256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminub256),
    );
    m.insert(
        "__builtin_ia32_pxor256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pxor256),
    );
    m.insert(
        "__builtin_ia32_por256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Por256),
    );
    m.insert(
        "__builtin_ia32_andnotsi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pandn256),
    );
    m.insert(
        "__builtin_ia32_pand256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pand256),
    );
    m.insert(
        "__builtin_ia32_pslldi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllidi256),
    );
    m.insert(
        "__builtin_ia32_psrldi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlidi256),
    );
    m.insert(
        "__builtin_ia32_psllwi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllwi256),
    );
    m.insert(
        "__builtin_ia32_psrlwi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlwi256),
    );
    m.insert(
        "__builtin_ia32_vpbroadcastb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi8_256),
    );
    m.insert(
        "__builtin_ia32_vpbroadcastw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi16_256),
    );
    m.insert(
        "__builtin_ia32_vpbroadcastd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi32_256),
    );
    m.insert(
        "__builtin_ia32_vpbroadcastq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetEpi64x256),
    );
    m.insert(
        "__builtin_ia32_permvarsi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Permutevar8x32),
    );
    m.insert(
        "_mm_dpbusd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusd128),
    );
    m.insert(
        "_mm_dpbusds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusds128),
    );
    m.insert(
        "_mm_dpwusd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd128),
    );
    m.insert(
        "_mm_dpwusds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds128),
    );
    m.insert(
        "_mm256_dpbusd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusd256),
    );
    m.insert(
        "_mm256_dpbusds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusds256),
    );
    m.insert(
        "_mm256_dpwusd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd256),
    );
    m.insert(
        "_mm256_dpwusds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds256),
    );
    m.insert(
        "_mm_dpbssd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssd128),
    );
    m.insert(
        "_mm_dpbssds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssds128),
    );
    m.insert(
        "_mm_dpbsud_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsud128),
    );
    m.insert(
        "_mm_dpbsuds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsuds128),
    );
    m.insert(
        "_mm_dpbuud_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuud128),
    );
    m.insert(
        "_mm_dpbuuds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuuds128),
    );
    m.insert(
        "_mm256_dpbssd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssd256),
    );
    m.insert(
        "_mm256_dpbssds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssds256),
    );
    m.insert(
        "_mm256_dpbsud_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsud256),
    );
    m.insert(
        "_mm256_dpbsuds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsuds256),
    );
    m.insert(
        "_mm256_dpbuud_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuud256),
    );
    m.insert(
        "_mm256_dpbuuds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuuds256),
    );
    m.insert(
        "_mm_dpwuud_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuud128),
    );
    m.insert(
        "_mm_dpwuuds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuuds128),
    );
    m.insert(
        "_mm_dpwssd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssd128),
    );
    m.insert(
        "_mm_dpwssds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssds128),
    );
    m.insert(
        "_mm256_dpwuud_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuud256),
    );
    m.insert(
        "_mm256_dpwuuds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuuds256),
    );
    m.insert(
        "_mm256_dpwssd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssd256),
    );
    m.insert(
        "_mm256_dpwssds_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssds256),
    );
    m.insert(
        "_mm_gf2p8mul_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Gf2p8mulb128),
    );
    m.insert(
        "_mm_gf2p8affine_epi64_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Gf2p8affineqb128),
    );
    m.insert(
        "_mm_gf2p8affineinv_epi64_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Gf2p8affineinvqb128),
    );
    m.insert(
        "_mm256_aesenc_epi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenc256),
    );
    m.insert(
        "_mm256_aesenclast_epi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenclast256),
    );
    m.insert(
        "_mm256_aesdec_epi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdec256),
    );
    m.insert(
        "_mm256_aesdeclast_epi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdeclast256),
    );
    m.insert(
        "_mm256_clmulepi64_epi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vpclmulqdq256),
    );
    m.insert(
        "__builtin_ia32_vpdpbusd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusd128),
    );
    m.insert(
        "__builtin_ia32_vpdpbusd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusd256),
    );
    m.insert(
        "__builtin_ia32_vpdpbusds128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusds128),
    );
    m.insert(
        "__builtin_ia32_vpdpbusds256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusds256),
    );
    m.insert(
        "__builtin_ia32_vpdpwusd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd128),
    );
    m.insert(
        "__builtin_ia32_vpdpwusd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd256),
    );
    m.insert(
        "__builtin_ia32_vpdpwusds128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds128),
    );
    m.insert(
        "__builtin_ia32_vpdpwusds256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds256),
    );
    m.insert(
        "__builtin_ia32_vpdpbssd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssd128),
    );
    m.insert(
        "__builtin_ia32_vpdpbssd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssd256),
    );
    m.insert(
        "__builtin_ia32_vpdpbssds128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssds128),
    );
    m.insert(
        "__builtin_ia32_vpdpbssds256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbssds256),
    );
    m.insert(
        "__builtin_ia32_vpdpbsud128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsud128),
    );
    m.insert(
        "__builtin_ia32_vpdpbsud256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsud256),
    );
    m.insert(
        "__builtin_ia32_vpdpbsuds128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsuds128),
    );
    m.insert(
        "__builtin_ia32_vpdpbsuds256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbsuds256),
    );
    m.insert(
        "__builtin_ia32_vpdpbuud128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuud128),
    );
    m.insert(
        "__builtin_ia32_vpdpbuud256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuud256),
    );
    m.insert(
        "__builtin_ia32_vpdpbuuds128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuuds128),
    );
    m.insert(
        "__builtin_ia32_vpdpbuuds256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbuuds256),
    );
    m.insert(
        "__builtin_ia32_vpdpwuud128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuud128),
    );
    m.insert(
        "__builtin_ia32_vpdpwuud256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuud256),
    );
    m.insert(
        "__builtin_ia32_vpdpwuuds128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuuds128),
    );
    m.insert(
        "__builtin_ia32_vpdpwuuds256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuuds256),
    );
    m.insert(
        "__builtin_ia32_vpdpwssd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssd128),
    );
    m.insert(
        "__builtin_ia32_vpdpwssd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssd256),
    );
    m.insert(
        "__builtin_ia32_vpdpwssds128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssds128),
    );
    m.insert(
        "__builtin_ia32_vpdpwssds256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssds256),
    );
    m.insert(
        "__builtin_ia32_gf2p8mulb",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Gf2p8mulb128),
    );
    m.insert(
        "__builtin_ia32_gf2p8affineqb",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Gf2p8affineqb128),
    );
    m.insert(
        "__builtin_ia32_gf2p8affineinvqb",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Gf2p8affineinvqb128),
    );
    m.insert(
        "__builtin_ia32_aesenc256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenc256),
    );
    m.insert(
        "__builtin_ia32_aesenclast256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesenclast256),
    );
    m.insert(
        "__builtin_ia32_aesdec256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdec256),
    );
    m.insert(
        "__builtin_ia32_aesdeclast256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Aesdeclast256),
    );
    m.insert(
        "__builtin_ia32_vpclmulqdq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Vpclmulqdq256),
    );
    m.insert(
        "__builtin_ia32_vsha512msg1",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha512msg1256),
    );
    m.insert(
        "__builtin_ia32_vsha512msg2",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha512msg2256),
    );
    m.insert(
        "__builtin_ia32_vsha512rnds2",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha512rnds2256),
    );
    // The `<immintrin.h>` SHA-512 names are compiler-known like
    // `_mm256_add_epi64` (see above). Measured on `k.c` (rsp references):
    // header wrappers with the lowering and regalloc changes leave 6; these
    // builtin names with both changes reach 0, matching GCC 16.2. Neither
    // change alone reaches 0 (see the PR attribution matrix).
    m.insert(
        "_mm256_sha512msg1_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha512msg1256),
    );
    m.insert(
        "_mm256_sha512msg2_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha512msg2256),
    );
    m.insert(
        "_mm256_sha512rnds2_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Sha512rnds2256),
    );
    // GCC-compatible aliases (GCC 16 uses _avx_ infix for the VEX VNNI forms,
    // and an odd dpwsud spelling for INT16 vpdpwusd; accept both spellings).
    m.insert(
        "_mm_dpbusd_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusd128),
    );
    m.insert(
        "_mm_dpbusds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusds128),
    );
    m.insert(
        "_mm_dpwusd_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd128),
    );
    m.insert(
        "_mm_dpwusds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds128),
    );
    m.insert(
        "_mm256_dpbusd_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusd256),
    );
    m.insert(
        "_mm256_dpbusds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpbusds256),
    );
    m.insert(
        "_mm256_dpwusd_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd256),
    );
    m.insert(
        "_mm256_dpwusds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds256),
    );
    m.insert(
        "_mm_dpwsud_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd128),
    );
    m.insert(
        "_mm_dpwsuds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds128),
    );
    m.insert(
        "_mm256_dpwsud_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusd256),
    );
    m.insert(
        "_mm256_dpwsuds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwusds256),
    );
    m.insert(
        "_mm_dpwssd_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssd128),
    );
    m.insert(
        "_mm_dpwssds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssds128),
    );
    m.insert(
        "_mm256_dpwssd_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssd256),
    );
    m.insert(
        "_mm256_dpwssds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwssds256),
    );
    m.insert(
        "_mm_dpwuud_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuud128),
    );
    m.insert(
        "_mm_dpwuuds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuuds128),
    );
    m.insert(
        "_mm256_dpwuud_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuud256),
    );
    m.insert(
        "_mm256_dpwuuds_avx_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Dpwuuds256),
    );
    m.insert(
        "__builtin_ia32_vzextsi128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Zext128to256),
    );
    m.insert(
        "__builtin_ia32_vbroadcasti128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Broadcast128to256),
    );
    m.insert(
        "__builtin_ia32_extracti128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cast256to128),
    );
    // __builtin_ia32_* names for the new SSE2 operations
    m.insert(
        "__builtin_ia32_paddw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddw128),
    );
    m.insert(
        "__builtin_ia32_psubw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubw128),
    );
    m.insert(
        "__builtin_ia32_pmulhw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhw128),
    );
    m.insert(
        "__builtin_ia32_pmaddwd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaddwd128),
    );
    m.insert(
        "__builtin_ia32_pcmpgtw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtw128),
    );
    m.insert(
        "__builtin_ia32_pcmpgtb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtb128),
    );
    m.insert(
        "__builtin_ia32_psllwi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllwi128),
    );
    m.insert(
        "__builtin_ia32_psrlwi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlwi128),
    );
    m.insert(
        "__builtin_ia32_psrawi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrawi128),
    );
    m.insert(
        "__builtin_ia32_psradi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psradi128),
    );
    m.insert(
        "__builtin_ia32_pslldi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslldi128),
    );
    m.insert(
        "__builtin_ia32_psrldi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrldi128),
    );
    m.insert(
        "__builtin_ia32_paddd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddd128),
    );
    m.insert(
        "__builtin_ia32_psubd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubd128),
    );
    m.insert(
        "__builtin_ia32_packssdw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packssdw128),
    );
    m.insert(
        "__builtin_ia32_packsswb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packsswb128),
    );
    m.insert(
        "__builtin_ia32_packuswb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packuswb128),
    );
    m.insert(
        "__builtin_ia32_punpcklbw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklbw128),
    );
    m.insert(
        "__builtin_ia32_punpckhbw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhbw128),
    );
    m.insert(
        "__builtin_ia32_punpcklwd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklwd128),
    );
    m.insert(
        "__builtin_ia32_punpckhwd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhwd128),
    );
    m.insert(
        "__builtin_ia32_pinsrw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrw128),
    );
    m.insert(
        "__builtin_ia32_pextrw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrw128),
    );
    m.insert(
        "__builtin_ia32_storeldi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Storeldi128),
    );
    m.insert(
        "__builtin_ia32_cvtsi128si32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsi128Si32),
    );
    m.insert(
        "__builtin_ia32_cvtsi32si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsi32Si128),
    );
    m.insert(
        "__builtin_ia32_cvtsi128si64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsi128Si64),
    );
    m.insert(
        "__builtin_ia32_cvtsd2si64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtsd2Si64),
    );
    m.insert(
        "__builtin_ia32_cvtss2si64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cvtss2Si64),
    );
    m.insert(
        "__builtin_ia32_pshuflw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshuflw128),
    );
    m.insert(
        "__builtin_ia32_pshufhw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufhw128),
    );

    // x86 SSE4.1 insert/extract builtins (__builtin_ia32_* names)
    m.insert(
        "__builtin_ia32_pinsrd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrd128),
    );
    m.insert(
        "__builtin_ia32_pextrd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrd128),
    );
    m.insert(
        "__builtin_ia32_pinsrb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrb128),
    );
    m.insert(
        "__builtin_ia32_pextrb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrb128),
    );
    m.insert(
        "__builtin_ia32_pinsrq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pinsrq128),
    );
    m.insert(
        "__builtin_ia32_pextrq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pextrq128),
    );

    // Hardware emission for ops that previously compiled as scalar C loops.
    m.insert(
        "_mm_adds_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddusb128),
    );
    m.insert(
        "_mm_adds_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddsb128),
    );
    m.insert(
        "_mm_adds_epu16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddusw128),
    );
    m.insert(
        "_mm_adds_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddsw128),
    );
    m.insert(
        "_mm_subs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubsw128),
    );
    m.insert(
        "_mm_andnot_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pandn128),
    );
    m.insert(
        "_mm_andnot_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndnPs),
    );
    m.insert(
        "_mm_andnot_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndnPd),
    );
    m.insert(
        "_mm_cmpeq_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqw128),
    );
    m.insert(
        "_mm_cmpgt_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtd128),
    );
    m.insert(
        "_mm_avg_epu8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pavgb128),
    );
    m.insert(
        "_mm_avg_epu16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pavgw128),
    );
    m.insert(
        "_mm_min_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsw128),
    );
    m.insert(
        "_mm_max_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsw128),
    );
    m.insert(
        "_mm_mulhi_epu16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhuw128),
    );
    m.insert(
        "_mm_add_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddq128),
    );
    m.insert(
        "_mm_sub_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubq128),
    );
    m.insert(
        "_mm_unpacklo_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckldq128),
    );
    m.insert(
        "_mm_unpackhi_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhdq128),
    );
    m.insert(
        "_mm_unpacklo_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklqdq128),
    );
    m.insert(
        "_mm_unpackhi_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhqdq128),
    );
    m.insert(
        "_mm_setzero_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Setzero128),
    );
    m.insert(
        "_mm_setzero_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SetzeroPs128),
    );
    m.insert(
        "_mm_setzero_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Setzero128),
    );
    m.insert(
        "_mm_testz_si128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Testz128),
    );

    m.insert(
        "_mm256_mullo_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulld256),
    );
    m.insert(
        "_mm256_sub_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubd256),
    );
    m.insert(
        "_mm256_add_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddq256),
    );
    m.insert(
        "_mm256_sub_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubq256),
    );
    // `_mm256_andnot_{si256,ps,pd}` are header macros (avx2intrin.h /
    // avxintrin.h) over the correct builtins. A frontend entry here made the
    // public names visible without <immintrin.h> and bound the float forms to
    // the integer VPANDN (AVX2) under -mavx, which GCC never does.
    m.insert(
        "_mm256_cmpeq_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqd256),
    );
    m.insert(
        "_mm256_cmpeq_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqq256),
    );
    m.insert(
        "_mm256_cmpgt_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtd256),
    );
    m.insert(
        "_mm256_cmpgt_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtq256),
    );
    for (name, bits) in [
        ("__builtin_lccc_imm1", 1),
        ("__builtin_lccc_imm2", 2),
        ("__builtin_lccc_imm8", 8),
    ] {
        m.insert(
            name,
            BuiltinInfo::intrinsic(BuiltinIntrinsic::X86CheckedImmediate(bits)),
        );
    }
    m.insert(
        "_mm256_extracti128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Extracti128),
    );
    m.insert(
        "__builtin_ia32_extract128i256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Extracti128),
    );
    m.insert(
        "_mm256_extractf128_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Extracti128),
    );
    m.insert(
        "_mm256_extractf128_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Extracti128),
    );
    m.insert(
        "_mm256_setzero_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Setzero256),
    );
    m.insert(
        "_mm256_setzero_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Setzero256),
    );
    m.insert(
        "_mm256_setzero_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Setzero256),
    );
    m.insert(
        "_mm256_add_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPs256),
    );
    m.insert(
        "_mm256_sub_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPs256),
    );
    m.insert(
        "_mm256_mul_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPs256),
    );
    m.insert(
        "_mm256_add_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPd256),
    );
    m.insert(
        "_mm256_sub_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPd256),
    );
    m.insert(
        "_mm256_mul_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPd256),
    );
    m.insert(
        "_mm256_loadu_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86LoaduPs256),
    );
    m.insert(
        "_mm256_storeu_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86StoreuPs256),
    );
    m.insert(
        "_mm256_loadu_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86LoaduPd256),
    );
    m.insert(
        "_mm256_storeu_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86StoreuPd256),
    );
    m.insert(
        "_mm256_permute2x128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Permute2x128),
    );
    m.insert(
        "_mm256_permute2f128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Permute2x128),
    );
    m.insert(
        "_mm256_permute2f128_ps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Permute2x128),
    );
    m.insert(
        "_mm256_permute2f128_pd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Permute2x128),
    );
    m.insert(
        "_mm256_permute4x64_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Permute4x64),
    );
    m.insert(
        "_mm256_shuffle_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufd256),
    );
    m.insert(
        "_mm256_unpacklo_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklbw256),
    );
    m.insert(
        "_mm256_unpackhi_epi8",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhbw256),
    );
    m.insert(
        "_mm256_unpacklo_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklwd256),
    );
    m.insert(
        "_mm256_unpackhi_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhwd256),
    );
    m.insert(
        "_mm256_unpacklo_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckldq256),
    );
    m.insert(
        "_mm256_unpackhi_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhdq256),
    );
    m.insert(
        "_mm256_unpacklo_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklqdq256),
    );
    m.insert(
        "_mm256_unpackhi_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhqdq256),
    );
    m.insert(
        "_mm256_slli_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslldqi256),
    );
    m.insert(
        "_mm256_srli_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrldqi256),
    );
    m.insert(
        "_mm256_bslli_epi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslldqi256),
    );
    m.insert(
        "_mm256_bsrli_epi128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrldqi256),
    );
    m.insert(
        "_mm256_slli_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllqi256),
    );
    m.insert(
        "_mm256_srli_epi64",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlqi256),
    );
    m.insert(
        "_mm256_mullo_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmullw256),
    );
    m.insert(
        "_mm256_mulhi_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhw256),
    );
    m.insert(
        "_mm256_min_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsd256),
    );
    m.insert(
        "_mm256_max_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsd256),
    );
    m.insert(
        "_mm256_cvtepu8_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovzxbw256),
    );
    m.insert(
        "_mm256_cvtepu8_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovzxbd256),
    );
    m.insert(
        "_mm256_cvtepu16_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovzxwd256),
    );
    m.insert(
        "_mm256_cvtepi8_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovsxbw256),
    );
    m.insert(
        "_mm256_cvtepi8_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovsxbd256),
    );
    m.insert(
        "_mm256_cvtepi16_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmovsxwd256),
    );
    m.insert(
        "_mm256_srai_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrawi256),
    );
    m.insert(
        "_mm256_srai_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psradi256),
    );
    m.insert(
        "_mm256_packs_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packssdw256),
    );
    m.insert(
        "_mm256_packus_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packuswb256),
    );
    m.insert(
        "_mm256_hadd_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddw256),
    );
    m.insert(
        "_mm256_hadd_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddd256),
    );
    m.insert(
        "_mm256_hadds_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddsw256),
    );
    m.insert(
        "_mm256_hsub_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubw256),
    );
    m.insert(
        "_mm256_hsub_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubd256),
    );
    m.insert(
        "_mm256_hsubs_epi16",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubsw256),
    );
    m.insert(
        "_mm256_abs_epi32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsd256),
    );
    m.insert(
        "_mm256_mul_epu32",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmuludq256),
    );
    m.insert(
        "_mm256_castsi128_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Zext128to256),
    );
    m.insert(
        "_mm256_castps128_ps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Zext128to256),
    );
    m.insert(
        "_mm256_castpd128_pd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Zext128to256),
    );
    m.insert(
        "_mm256_castps256_ps128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cast256to128),
    );
    m.insert(
        "_mm256_castpd256_pd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Cast256to128),
    );
    m.insert(
        "_mm256_lddqu_si256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Loadu256),
    );

    // Canonical GNU spellings for already implemented native vector operations.
    m.insert(
        "__builtin_ia32_addpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPd),
    );
    m.insert(
        "__builtin_ia32_addpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPd256),
    );
    m.insert(
        "__builtin_ia32_addps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPs),
    );
    m.insert(
        "__builtin_ia32_addps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddPs256),
    );
    m.insert(
        "__builtin_ia32_addsd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddSd),
    );
    m.insert(
        "__builtin_ia32_addss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AddSs),
    );
    m.insert(
        "__builtin_ia32_andnpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndnPd),
    );
    m.insert(
        "__builtin_ia32_andnps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndnPs),
    );
    m.insert(
        "__builtin_ia32_andpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndPd),
    );
    m.insert(
        "__builtin_ia32_andps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AndPs),
    );
    m.insert(
        "__builtin_ia32_divsd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86DivSd),
    );
    m.insert(
        "__builtin_ia32_divss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86DivSs),
    );
    m.insert(
        "__builtin_ia32_loadupd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86LoaduPd256),
    );
    m.insert(
        "__builtin_ia32_loadups256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86LoaduPs256),
    );
    m.insert(
        "__builtin_ia32_maxsd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaxSd),
    );
    m.insert(
        "__builtin_ia32_maxss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MaxSs),
    );
    m.insert(
        "__builtin_ia32_minsd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MinSd),
    );
    m.insert(
        "__builtin_ia32_minss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MinSs),
    );
    m.insert(
        "__builtin_ia32_mulpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPd),
    );
    m.insert(
        "__builtin_ia32_mulpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPd256),
    );
    m.insert(
        "__builtin_ia32_mulps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPs),
    );
    m.insert(
        "__builtin_ia32_mulps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulPs256),
    );
    m.insert(
        "__builtin_ia32_mulsd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulSd),
    );
    m.insert(
        "__builtin_ia32_mulss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86MulSs),
    );
    m.insert(
        "__builtin_ia32_orpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86OrPd),
    );
    m.insert(
        "__builtin_ia32_orps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86OrPs),
    );
    m.insert(
        "__builtin_ia32_pabsd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pabsd256),
    );
    m.insert(
        "__builtin_ia32_packssdw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packssdw256),
    );
    m.insert(
        "__builtin_ia32_packsswb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packsswb256),
    );
    m.insert(
        "__builtin_ia32_packuswb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Packuswb256),
    );
    m.insert(
        "__builtin_ia32_paddq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddq128),
    );
    m.insert(
        "__builtin_ia32_paddq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddq256),
    );
    m.insert(
        "__builtin_ia32_paddsb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddsb128),
    );
    m.insert(
        "__builtin_ia32_paddsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddsw128),
    );
    m.insert(
        "__builtin_ia32_paddusb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddusb128),
    );
    m.insert(
        "__builtin_ia32_paddusw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Paddusw128),
    );
    m.insert(
        "__builtin_ia32_pandn128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pandn128),
    );
    m.insert(
        "__builtin_ia32_pavgb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pavgb128),
    );
    m.insert(
        "__builtin_ia32_pavgw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pavgw128),
    );
    m.insert(
        "__builtin_ia32_pcmpeqd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqd256),
    );
    m.insert(
        "__builtin_ia32_pcmpeqq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqq256),
    );
    m.insert(
        "__builtin_ia32_pcmpeqw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpeqw128),
    );
    m.insert(
        "__builtin_ia32_pcmpgtb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtb256),
    );
    m.insert(
        "__builtin_ia32_pcmpgtd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtd128),
    );
    m.insert(
        "__builtin_ia32_pcmpgtd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtd256),
    );
    m.insert(
        "__builtin_ia32_pcmpgtq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pcmpgtq256),
    );
    m.insert(
        "__builtin_ia32_phaddd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddd256),
    );
    m.insert(
        "__builtin_ia32_phaddw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddw256),
    );
    m.insert(
        "__builtin_ia32_phaddsw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phaddsw256),
    );
    m.insert(
        "__builtin_ia32_phsubd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubd256),
    );
    m.insert(
        "__builtin_ia32_phsubsw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubsw256),
    );
    m.insert(
        "__builtin_ia32_phsubw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Phsubw256),
    );
    m.insert(
        "__builtin_ia32_pmaxsd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsd128),
    );
    m.insert(
        "__builtin_ia32_pmaxsb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsb128),
    );
    m.insert(
        "__builtin_ia32_pmaxsb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsb256),
    );
    m.insert(
        "__builtin_ia32_pmaxsd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsd256),
    );
    m.insert(
        "__builtin_ia32_pmaxud128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxud128),
    );
    m.insert(
        "__builtin_ia32_pmaxud256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxud256),
    );
    m.insert(
        "__builtin_ia32_pmaxuw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxuw128),
    );
    m.insert(
        "__builtin_ia32_pminuw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminuw128),
    );
    m.insert(
        "__builtin_ia32_pmaxuw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxuw256),
    );
    m.insert(
        "__builtin_ia32_pminuw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminuw256),
    );
    m.insert(
        "__builtin_ia32_pmaxsw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsw256),
    );
    m.insert(
        "__builtin_ia32_pminsw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsw256),
    );
    m.insert(
        "__builtin_ia32_pminsb128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsb128),
    );
    m.insert(
        "__builtin_ia32_pminsb256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsb256),
    );
    m.insert(
        "__builtin_ia32_pminsd128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsd128),
    );
    m.insert(
        "__builtin_ia32_pminud128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminud128),
    );
    m.insert(
        "__builtin_ia32_pminud256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminud256),
    );
    m.insert(
        "__builtin_ia32_pmaxsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmaxsw128),
    );
    m.insert(
        "__builtin_ia32_pminsd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsd256),
    );
    m.insert(
        "__builtin_ia32_pminsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pminsw128),
    );
    m.insert(
        "__builtin_ia32_pmulhuw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhuw128),
    );
    m.insert(
        "__builtin_ia32_pmulhw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulhw256),
    );
    m.insert(
        "__builtin_ia32_pmulld256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmulld256),
    );
    m.insert(
        "__builtin_ia32_pmullw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmullw256),
    );
    m.insert(
        "__builtin_ia32_pmuludq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pmuludq256),
    );
    m.insert(
        "__builtin_ia32_pshufd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufd128),
    );
    m.insert(
        "__builtin_ia32_pshufd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufd256),
    );
    m.insert(
        "__builtin_ia32_pshufhw",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshufhw128),
    );
    m.insert(
        "__builtin_ia32_pshuflw",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pshuflw128),
    );
    m.insert(
        "__builtin_ia32_pslldqi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslldqi256),
    );
    m.insert(
        "__builtin_ia32_psllqi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllqi256),
    );
    m.insert(
        "__builtin_ia32_psllw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllw128),
    );
    m.insert(
        "__builtin_ia32_pslld128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Pslld128),
    );
    m.insert(
        "__builtin_ia32_psllq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psllq128),
    );
    m.insert(
        "__builtin_ia32_psrld128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrld128),
    );
    m.insert(
        "__builtin_ia32_psrlq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlq128),
    );
    m.insert(
        "__builtin_ia32_psraw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psraw128),
    );
    m.insert(
        "__builtin_ia32_psrad128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrad128),
    );
    m.insert(
        "__builtin_ia32_psradi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psradi256),
    );
    m.insert(
        "__builtin_ia32_psrawi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrawi256),
    );
    m.insert(
        "__builtin_ia32_psrldqi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrldqi256),
    );
    m.insert(
        "__builtin_ia32_psrlqi256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlqi256),
    );
    m.insert(
        "__builtin_ia32_psrlw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psrlw128),
    );
    m.insert(
        "__builtin_ia32_psubd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubd256),
    );
    m.insert(
        "__builtin_ia32_psubq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubq128),
    );
    m.insert(
        "__builtin_ia32_psubq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubq256),
    );
    m.insert(
        "__builtin_ia32_psubsw128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Psubsw128),
    );
    m.insert(
        "__builtin_ia32_punpckhbw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhbw256),
    );
    m.insert(
        "__builtin_ia32_punpckhdq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhdq128),
    );
    m.insert(
        "__builtin_ia32_punpckhdq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhdq256),
    );
    m.insert(
        "__builtin_ia32_punpckhqdq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhqdq128),
    );
    m.insert(
        "__builtin_ia32_punpckhqdq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhqdq256),
    );
    m.insert(
        "__builtin_ia32_punpckhwd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckhwd256),
    );
    m.insert(
        "__builtin_ia32_punpcklbw256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklbw256),
    );
    m.insert(
        "__builtin_ia32_punpckldq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckldq128),
    );
    m.insert(
        "__builtin_ia32_punpckldq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpckldq256),
    );
    m.insert(
        "__builtin_ia32_punpcklqdq128",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklqdq128),
    );
    m.insert(
        "__builtin_ia32_punpcklqdq256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklqdq256),
    );
    m.insert(
        "__builtin_ia32_punpcklwd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86Punpcklwd256),
    );
    m.insert(
        "__builtin_ia32_subpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPd),
    );
    m.insert(
        "__builtin_ia32_subpd256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPd256),
    );
    m.insert(
        "__builtin_ia32_subps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPs),
    );
    m.insert(
        "__builtin_ia32_subps256",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubPs256),
    );
    m.insert(
        "__builtin_ia32_subsd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubSd),
    );
    m.insert(
        "__builtin_ia32_subss",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86SubSs),
    );
    m.insert(
        "__builtin_ia32_xorpd",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86XorPd),
    );
    m.insert(
        "__builtin_ia32_xorps",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::X86XorPs),
    );

    for &(public, raw, private, test) in crate::common::avx_test::AVX_TESTS {
        for name in [public, raw, private] {
            m.insert(
                name,
                BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AvxTest(test)),
            );
        }
    }
    for &(public, raw, private, op) in crate::common::avx_widen::AVX_WIDEN {
        for name in [public, raw, private] {
            m.insert(
                name,
                BuiltinInfo::intrinsic(BuiltinIntrinsic::X86AvxWiden(op)),
            );
        }
    }
    // C23 / C2y <stdbit.h> type-generic bit and rotate builtins + GCC 15/16 C2y builtins
    for &name in &super::stdbit::STDC_BIT_BUILTINS {
        m.insert(name, BuiltinInfo::intrinsic(BuiltinIntrinsic::StdcBit));
    }
    m.insert(
        "__builtin_counted_by_ref",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::CountedByRef),
    );
    m.insert(
        "__builtin_assoc_barrier",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::AssocBarrier),
    );
    m.insert(
        "__builtin_clear_padding",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::ClearPadding),
    );
    for &name in &super::gcc16_builtins::GCC16_GENERIC_BIT_BUILTINS {
        m.insert(
            name,
            BuiltinInfo::intrinsic(BuiltinIntrinsic::Gcc16GenericBit),
        );
    }
    for &name in &super::gcc16_builtins::GCC16_CARRY_BUILTINS {
        m.insert(name, BuiltinInfo::intrinsic(BuiltinIntrinsic::Gcc16Carry));
    }
    for &name in &super::gcc16_builtins::GCC16_BSWAP_BITREV_BUILTINS {
        m.insert(
            name,
            BuiltinInfo::intrinsic(BuiltinIntrinsic::Gcc16BswapBitrev),
        );
    }
    m.insert(
        "__builtin_issignaling",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::IsSignaling),
    );
    m.insert(
        "__builtin_iseqsig",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::IsEqSig),
    );
    m.insert(
        "__builtin_speculation_safe_value",
        BuiltinInfo::intrinsic(BuiltinIntrinsic::SpeculationSafeValue),
    );

    // Every library builtin GCC has a prototype for and nothing above gave a
    // lowering of its own: a call of the library function. Before the table
    // the names had to be written out one by one, and each one nobody had
    // written was an undeclared function (`__builtin_tan`, `__builtin_atan2`,
    // `__builtin_strnlen`, `__builtin_isdigit`: 234 of them).
    for name in libc_builtin_names() {
        m.entry(name).or_insert_with(|| BuiltinInfo::library(name));
    }

    m
});

/// How a builtin should be handled during lowering.
#[derive(Debug, Clone)]
pub struct BuiltinInfo {
    pub kind: BuiltinKind,
}

/// The kind of builtin behavior.
#[derive(Debug, Clone)]
pub enum BuiltinKind {
    /// Map directly to a libc function call.
    LibcAlias(String),
    /// Return the first argument unchanged (__builtin_expect).
    Identity,
    /// Evaluate to a compile-time float constant.
    ConstantF64(f64),
    /// Evaluate to a compile-time _Float128 constant (full 16-byte IEEE-754
    /// binary128 payload; glibc math uses __builtin_huge_valf128 etc.).
    ConstantF128([u8; 16]),
    /// Requires special codegen (CLZ, CTZ, popcount, bswap, etc.).
    Intrinsic(BuiltinIntrinsic),
}

/// Intrinsics that need target-specific codegen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinIntrinsic {
    X86AvxWiden(crate::common::avx_widen::AvxWiden),
    X86AvxTest(crate::common::avx_test::AvxTest),
    Clz,
    Ctz,
    /// ffs(x) = x == 0 ? 0 : ctz(x) + 1 — find first set bit (1-indexed)
    Ffs,
    Clrsb,
    Popcount,
    Bswap,
    Fence,
    FpCompare,
    Parity,
    /// creal/crealf/creall: extract real part of complex number
    ComplexReal,
    /// cimag/cimagf/cimagl: extract imaginary part of complex number
    ComplexImag,
    /// conj/conjf/conjl: compute complex conjugate
    ComplexConj,
    /// __builtin_fpclassify(nan, inf, norm, subnorm, zero, x) -> int
    FpClassify,
    /// __builtin_isnan(x) -> int (1 if NaN, 0 otherwise)
    IsNan,
    /// __builtin_isinf(x) -> int (1 if +/-inf, 0 otherwise)
    IsInf,
    /// __builtin_isfinite(x) -> int (1 if finite, 0 otherwise)
    IsFinite,
    /// __builtin_isnormal(x) -> int (1 if normal, 0 otherwise)
    IsNormal,
    /// __builtin_signbit(x) -> int (nonzero if sign bit set)
    SignBit,
    /// __builtin_isinf_sign(x) -> int (-1 if -inf, 1 if +inf, 0 otherwise)
    IsInfSign,
    /// __builtin_alloca(size) -> dynamic stack allocation
    Alloca,
    /// __builtin_complex(real, imag) -> construct complex number
    ComplexConstruct,
    /// __builtin_va_start(ap, last) -> initialize va_list (lowered specially in IR)
    VaStart,
    /// __builtin_va_end(ap) -> cleanup va_list (lowered specially in IR)
    VaEnd,
    /// __builtin_va_copy(dest, src) -> copy va_list (lowered specially in IR)
    VaCopy,
    /// __builtin_constant_p(expr) -> 1 if expr is a compile-time constant, 0 otherwise
    ConstantP,
    /// __builtin_object_size(ptr, type) -> size of object ptr points to, or -1/0 if unknown
    ObjectSize,
    /// __builtin_classify_type(expr) -> integer type class of the expression's type
    ClassifyType,
    /// C23 / C2y `__builtin_stdc_*` type-generic bit and rotate builtins
    StdcBit,
    /// GCC 15/16 `__builtin_counted_by_ref(p->fam)`
    CountedByRef,
    /// GCC `__builtin_assoc_barrier(expr)`
    AssocBarrier,
    /// C23 / GCC `__builtin_clear_padding(ptr)`
    ClearPadding,
    /// GCC `__builtin_memcmp_eq(p, q, n)` -> 0 if equal, **1** otherwise.
    /// Unlike `__builtin_memcmp` it must not return memcmp's signed byte
    /// difference; GCC 16.2 emits `test eax,eax; setne al` after the call.
    MemcmpEq,
    /// GCC `__builtin_stack_save()` -> opaque `void *` stack watermark.
    StackSave,
    /// GCC `__builtin_stack_restore(p)` -> void, resets SP to a watermark.
    StackRestore,
    /// GCC `__builtin_cexpi(x)` -> `_Complex double` = cos(x) + i*sin(x).
    /// Lowered through glibc `sincos` (ONE libcall) rather than two separate
    /// sin/cos calls, and constructed in LCCC's pointer-backed complex form so
    /// no target's complex-return ABI is involved.
    Cexpi,
    /// GCC 16.2 type-generic bit builtins (`__builtin_{clzg,ctzg,popcountg,parityg,ffsg,clrsbg}`)
    Gcc16GenericBit,
    /// GCC / Clang unsigned carry/borrow chain builtins (`__builtin_{addc,subc}{b,s,,l,ll}`)
    Gcc16Carry,
    /// `__builtin_bswap128` and `__builtin_bitreverse{8,16,32,64}`
    Gcc16BswapBitrev,
    /// `__builtin_issignaling(x)`
    IsSignaling,
    /// `__builtin_iseqsig(x, y)`
    IsEqSig,
    /// `__builtin_speculation_safe_value(val [, failval])`
    SpeculationSafeValue,
    /// `_Float16` / `__bf16` math & constant builtins (`__builtin_*f16*`)
    HalfFloat,
    /// No-op builtin (evaluates args, returns 0)
    Nop,
    /// __builtin_cpu_init() - no-op, glibc handles CPU feature detection init
    CpuInit,
    /// __builtin_cpu_supports("feature") - folds on the effective feature set
    /// (1 = the backend guarantees the feature for this invocation)
    CpuSupports,
    /// __builtin_cpu_is("cpu") - runtime comparison against libgcc's `__cpu_model`
    CpuIs,
    /// __builtin_add_overflow(a, b, result_ptr) -> bool (1 if overflow)
    AddOverflow,
    /// __builtin_sub_overflow(a, b, result_ptr) -> bool (1 if overflow)
    SubOverflow,
    /// __builtin_mul_overflow(a, b, result_ptr) -> bool (1 if overflow)
    MulOverflow,
    /// __builtin_add_overflow_p(a, b, (T)0) -> bool (1 if a+b overflows type T)
    AddOverflowP,
    /// __builtin_sub_overflow_p(a, b, (T)0) -> bool (1 if a-b overflows type T)
    SubOverflowP,
    /// __builtin_mul_overflow_p(a, b, (T)0) -> bool (1 if a*b overflows type T)
    MulOverflowP,
    /// __builtin_frame_address(level) -> returns frame pointer
    FrameAddress,
    /// __builtin_return_address(level) -> returns return address
    ReturnAddress,
    /// __builtin_setjmp(buffer) -> returns 0 initially, 1 after builtin longjmp.
    BuiltinSetjmp,
    /// __builtin_longjmp(buffer, 1) -> non-local transfer.
    BuiltinLongjmp,
    /// __builtin_apply_args() -> void* save area with the incoming arguments.
    ApplyArgs,
    /// __builtin_apply(func, args, size) -> void* result block.
    Apply,
    /// __builtin_return(block) -> returns from the current function.
    BuiltinReturn,
    /// __builtin_ia32_rdtsc() - 64-bit timestamp counter
    X86Rdtsc,
    /// __builtin_ia32_rdtscp(&aux) - rdtscp with aux store
    X86Rdtscp,
    /// Generic SIMD intrinsic family: __lccc_simd{128|256|512}_{i|ps|pd}_{mnemonic}.
    /// The instruction mnemonic is part of the name; lowering maps it to an
    /// IntrinsicOp via a table (single audit point for ~1500 intrinsics).
    LcccSimd,
    // X86 SSE intrinsics
    X86Lfence,
    X86Mfence,
    X86Sfence,
    X86Pause,
    X86Vzeroupper,
    X86Clflush,
    X86Movnti,
    X86Movnti64,
    /// SSE1 `MOVNTQ` semantics (`_mm_stream_pi`): an 8-byte non-temporal
    /// store, lowered without touching MMX state (see `lower_movntq_builtin`).
    X86Movntq,
    X86Movntdq,
    X86Movntpd,
    X86Movntps,
    X86Movntdq256,
    X86Movntpd256,
    X86Movntps256,
    X86Movntdqa128,
    X86Movntdqa256,
    X86MaskLoadPs128,
    X86MaskLoadPd128,
    X86MaskLoadD128,
    X86MaskLoadQ128,
    X86MaskLoadPs256,
    X86MaskLoadPd256,
    X86MaskLoadD256,
    X86MaskLoadQ256,
    X86MaskStorePs128,
    X86MaskStorePd128,
    X86MaskStoreD128,
    X86MaskStoreQ128,
    X86MaskStorePs256,
    X86MaskStorePd256,
    X86MaskStoreD256,
    X86MaskStoreQ256,
    X86Loaddqu,
    X86Storedqu,
    /// `_mm_load{,u}_ps` / `_mm_store{,u}_ps`: the same 16-byte copy as
    /// `X86Loaddqu`/`X86Storedqu`, but SSE1 (MOVUPS), so an SSE1-only target
    /// keeps them.
    X86LoadPs,
    X86StorePs,
    X86Pcmpeqb128,
    X86Pcmpeqd128,
    X86Psubusb128,
    X86Psubsb128,
    X86Por128,
    X86Pand128,
    X86Pxor128,
    X86Pmovmskb128,
    X86Set1Epi8,
    X86Set1Epi32,
    X86Crc32_8,
    X86Crc32_16,
    X86Crc32_32,
    X86Crc32_64,
    // BMI2 BZHI: `__builtin_ia32_bzhi_si` / `__builtin_ia32_bzhi_di`
    X86Bzhi32,
    X86Bzhi64,
    // BMI2 PDEP/PEXT: `__builtin_ia32_{pdep,pext}_{si,di}`
    X86Pdep32,
    X86Pdep64,
    X86Pext32,
    X86Pext64,
    // AES-NI intrinsics
    X86Aesenc128,
    X86Aesenclast128,
    X86Aesdec128,
    X86Aesdeclast128,
    X86Aesimc128,
    X86Aeskeygenassist128,
    // SHA-NI
    X86Sha1rnds4128,
    X86Sha1nexte128,
    X86Sha1msg1128,
    X86Sha1msg2128,
    X86Sha256rnds2128,
    X86Sha256msg1128,
    X86Sha256msg2128,
    // CLMUL
    X86Pclmulqdq128,
    // SSE2 shift/shuffle
    X86Pslldqi128, // _mm_slli_si128 (byte shift left)
    X86Psrldqi128, // _mm_srli_si128 (byte shift right)
    X86Psllqi128,  // _mm_slli_epi64 (bit shift left per 64-bit lane)
    X86Psrlqi128,  // _mm_srli_epi64 (bit shift right per 64-bit lane)
    X86Pshufd128,  // _mm_shuffle_epi32
    X86Loadldi128, // _mm_loadl_epi64 (load low 64 bits)
    // SSE2 packed 16-bit operations
    X86Paddw128,   // _mm_add_epi16 (PADDW)
    X86Psubw128,   // _mm_sub_epi16 (PSUBW)
    X86Pmulhw128,  // _mm_mulhi_epi16 (PMULHW)
    X86Pmaddwd128, // _mm_madd_epi16 (PMADDWD)
    X86Pcmpgtw128, // _mm_cmpgt_epi16 (PCMPGTW)
    X86Pcmpgtb128, // _mm_cmpgt_epi8 (PCMPGTB)
    X86Psllwi128,  // _mm_slli_epi16 (PSLLW imm)
    X86Psrlwi128,  // _mm_srli_epi16 (PSRLW imm)
    X86Psrawi128,  // _mm_srai_epi16 (PSRAW imm)
    X86Psradi128,  // _mm_srai_epi32 (PSRAD imm)
    X86Pslldi128,  // _mm_slli_epi32 (PSLLD imm)
    X86Psrldi128,  // _mm_srli_epi32 (PSRLD imm)
    // SSE2 packed 32-bit operations
    X86Paddd128, // _mm_add_epi32 (PADDD)
    X86Psubd128, // _mm_sub_epi32 (PSUBD)
    // SSE2 pack/unpack
    X86Packssdw128,  // _mm_packs_epi32 (PACKSSDW)
    X86Packsswb128,  // _mm_packs_epi16 (PACKSSWB)
    X86Packuswb128,  // _mm_packus_epi16 (PACKUSWB)
    X86Punpcklbw128, // _mm_unpacklo_epi8 (PUNPCKLBW)
    X86Punpckhbw128, // _mm_unpackhi_epi8 (PUNPCKHBW)
    X86Punpcklwd128, // _mm_unpacklo_epi16 (PUNPCKLWD)
    X86Punpckhwd128, // _mm_unpackhi_epi16 (PUNPCKHWD)
    // SSE2 set/insert/extract/convert
    X86Set1Epi16,    // _mm_set1_epi16 (splat 16-bit)
    X86Pinsrw128,    // _mm_insert_epi16 (PINSRW)
    X86Pextrw128,    // _mm_extract_epi16 (PEXTRW)
    X86Storeldi128,  // _mm_storel_epi64 (MOVQ store)
    X86Cvtsi128Si32, // _mm_cvtsi128_si32 (MOVD extract)
    X86Cvtsi32Si128, // _mm_cvtsi32_si128 (MOVD insert)
    X86Cvtsi128Si64, // _mm_cvtsi128_si64
    X86Cvtsd2Si64,   // _mm_cvtsd_si64 (cvtsd2si with a 64-bit destination)
    X86Cvtss2Si64,   // _mm_cvtss_si64 (cvtss2si with a 64-bit destination)
    X86Pshuflw128,   // _mm_shufflelo_epi16 (PSHUFLW)
    X86Pshufhw128,   // _mm_shufflehi_epi16 (PSHUFHW)
    // SSE4.1 insert/extract operations
    X86Pinsrd128,     // _mm_insert_epi32 (PINSRD)
    X86Pextrd128,     // _mm_extract_epi32 (PEXTRD)
    X86Pinsrb128,     // _mm_insert_epi8 (PINSRB)
    X86Pextrb128,     // _mm_extract_epi8 (PEXTRB)
    X86Pinsrq128,     // _mm_insert_epi64 (PINSRQ)
    X86Pextrq128,     // _mm_extract_epi64 (PEXTRQ)
    X86Paddb128,      // _mm_add_epi8 (PADDB)
    X86Psubb128,      // _mm_sub_epi8 (PSUBB)
    X86Psubusw128,    // _mm_subs_epu16 (PSUBUSW)
    X86Psadbw128,     // _mm_sad_epu8 (PSADBW)
    X86Pmullw128,     // _mm_mullo_epi16 (PMULLW)
    X86Pmaddubsw128,  // _mm_maddubs_epi16 (PMADDUBSW, SSSE3)
    X86Phaddw128,     // _mm_hadd_epi16 (PHADDW, SSSE3)
    X86Phaddd128,     // _mm_hadd_epi32 (PHADDD, SSSE3)
    X86Phsubw128,     // _mm_hsub_epi16 (SSSE3)
    X86Phsubd128,     // _mm_hsub_epi32 (SSSE3)
    X86Phaddsw128,    // _mm_hadds_epi16 (SSSE3)
    X86Phsubsw128,    // _mm_hsubs_epi16 (SSSE3)
    X86Psignb128,     // _mm_sign_epi8 (SSSE3)
    X86Psignw128,     // _mm_sign_epi16 (SSSE3)
    X86Psignd128,     // _mm_sign_epi32 (SSSE3)
    X86Pmulhrsw128,   // _mm_mulhrs_epi16 (SSSE3)
    X86Pshufb128,     // _mm_shuffle_epi8 (PSHUFB, SSSE3)
    X86Pabsb128,      // _mm_abs_epi8 (PABSB, SSSE3)
    X86Pabsw128,      // _mm_abs_epi16 (PABSW, SSSE3)
    X86Pabsd128,      // _mm_abs_epi32 (PABSD, SSSE3)
    X86Palignr128,    // _mm_alignr_epi8 (PALIGNR, SSSE3)
    X86Pmaxub128,     // _mm_max_epu8 (PMAXUB)
    X86Pminub128,     // _mm_min_epu8 (PMINUB)
    X86MaxPs128,      // __builtin_ia32_maxps (MAXPS) — GCC vector-extension builtin
    X86MinPs128,      // __builtin_ia32_minps (MINPS)
    X86ShufPsValue,   // __builtin_ia32_shufps (SHUFPS imm8) — by-value raw builtin
    X86CvtPd2PsValue, // __builtin_ia32_cvtpd2ps (CVTPD2PS) — by-value raw builtin
    ShuffleVector,    // __builtin_shufflevector (any lane count; one result lane per index)
    Shuffle,          // __builtin_shuffle(v[, v2], mask) — GCC vector-extension permute
    X86MaxPs256V,     // __builtin_ia32_maxps256 (VMAXPS ymm)
    X86MinPs256V,     // __builtin_ia32_minps256 (VMINPS ymm)
    X86AndPs256V,     // __builtin_ia32_andps256 (VANDPS ymm, bitwise)
    X86OrPs256V,      // __builtin_ia32_orps256 (bitwise, AVX)
    X86XorPs256V,     // __builtin_ia32_xorps256 (bitwise, AVX)
    X86AndNotPs256V,  // __builtin_ia32_andnps256 (bitwise, AVX)
    X86AndPd256V,     // __builtin_ia32_andpd256 (bitwise, AVX)
    X86OrPd256V,      // __builtin_ia32_orpd256 (bitwise, AVX)
    X86XorPd256V,     // __builtin_ia32_xorpd256 (bitwise, AVX)
    X86AndNotPd256V,  // __builtin_ia32_andnpd256 (bitwise, AVX)
    X86CmpPs256V,     // __builtin_ia32_cmpps256 (VCMPPS ymm, imm8)
    X86Vextractf128V, // __builtin_ia32_vextractf128_ps256 (VEXTRACTF128)
    X86Pblendvb128,   // _mm_blendv_epi8 (PBLENDVB, SSE4.1)
    X86Pblendw128,    // _mm_blend_epi16 (PBLENDW, SSE4.1)
    X86Pmovzxbw128,   // _mm_cvtepu8_epi16 (PMOVZXBW, SSE4.1)
    X86Pmovzxwd128,   // _mm_cvtepu16_epi32 (PMOVZXWD, SSE4.1)
    X86Psllw128,      // _mm_sll_epi16 (PSLLW variable)
    X86Psrlw128,      // _mm_srl_epi16 (PSRLW variable)
    X86Pslld128,      // _mm_sll_epi32 (count in XMM)
    X86Psllq128,      // _mm_sll_epi64 (count in XMM)
    X86Psrld128,      // _mm_srl_epi32 (count in XMM)
    X86Psrlq128,      // _mm_srl_epi64 (count in XMM)
    X86Psraw128,      // _mm_sra_epi16 (count in XMM)
    X86Psrad128,      // _mm_sra_epi32 (count in XMM)
    // AVX2 256-bit
    X86Loadu256,
    X86Storeu256,
    X86Load256,
    X86Store256,
    X86Paddb256,
    X86Paddw256,
    X86Paddd256,
    X86Psubb256,
    X86Psubw256,
    X86Psubusw256,
    X86Psadbw256,
    X86Pmaddubsw256,
    X86Pmaddwd256,
    X86Pcmpeqb256,
    X86Pcmpgtb256,
    X86Pmovmskb256,
    X86Pshufb256,
    X86Pabsb256,
    X86Pabsw256,
    X86Pmaxub256,
    X86Pminub256,
    X86Pxor256,
    X86Por256,
    X86Pand256,
    X86Psllidi256,
    X86Psrlidi256,
    X86Psllwi256,
    X86Psrlwi256,
    X86Broadcast128to256,
    X86Zext128to256,
    X86Cast256to128,
    X86Insert128to256,
    /// AVX1 `vinsertf128`: a 256-bit value with one 128-bit half replaced.
    /// Distinct from `X86Insert128to256`, which is the AVX2 `vinserti128`.
    X86Vinsertf128,
    X86SetEpi8_256,
    X86SetEpi16_256,
    X86SetEpi32_256,
    X86SetEpi64x256,
    X86Permutevar8x32,
    /// Float SSE ops. The bundled headers implement these via scalar
    /// __builtin_memcpy fallbacks (catastrophic); map the common ones to the
    /// native instructions. xorps/andps/orps are bitwise — pxor/pand/por is
    /// the identical operation on the same registers.
    X86XorPs,
    X86AndPs,
    X86OrPs,
    X86AndnPs,
    X86XorPd,
    X86AndPd,
    X86OrPd,
    X86AndnPd,
    X86AddPs,
    X86SubPs,
    X86MulPs,
    X86AddPd,
    // Scalar (single-lane) SSE float ops.  Each is one hardware instruction
    // that writes the low lane and preserves the rest of the destination.
    X86AddSd,
    X86SubSd,
    X86MulSd,
    X86DivSd,
    X86MinSd,
    X86MaxSd,
    X86SqrtSd,
    X86AddSs,
    X86SubSs,
    X86MulSs,
    X86DivSs,
    X86MinSs,
    X86MaxSs,
    X86SqrtSs,
    X86SubPd,
    X86MulPd,
    X86MulEpu32,
    X86MulEpi32,
    X86MulloEpi32,
    /// Free 128-bit reinterpret casts (no instruction): _mm_castsi128_ps etc.
    X86CastReinterpret,
    // AVX-VNNI / AVX-VNNI-INT8 / AVX-VNNI-INT16
    X86Dpbusd128,
    X86Dpbusds128,
    X86Dpwusd128,
    X86Dpwusds128,
    X86Dpbusd256,
    X86Dpbusds256,
    X86Dpwusd256,
    X86Dpwusds256,
    X86Dpbssd128,
    X86Dpbssds128,
    X86Dpbsud128,
    X86Dpbsuds128,
    X86Dpbuud128,
    X86Dpbuuds128,
    X86Dpbssd256,
    X86Dpbssds256,
    X86Dpbsud256,
    X86Dpbsuds256,
    X86Dpbuud256,
    X86Dpbuuds256,
    X86Dpwuud128,
    X86Dpwuuds128,
    X86Dpwssd128,
    X86Dpwssds128,
    X86Dpwuud256,
    X86Dpwuuds256,
    X86Dpwssd256,
    X86Dpwssds256,
    // GFNI
    X86Gf2p8mulb128,
    X86Gf2p8affineqb128,
    X86Gf2p8affineinvqb128,
    // VAES 256 + VPCLMULQDQ 256
    X86Aesenc256,
    X86Aesenclast256,
    X86Aesdec256,
    X86Aesdeclast256,
    X86Vpclmulqdq256,
    X86Sha512msg1256,
    X86Sha512msg2256,
    X86Sha512rnds2256,
    // SSE2/SSE4.1 previously scalar
    X86Paddusb128,
    X86Paddsb128,
    X86Paddusw128,
    X86Paddsw128,
    X86Psubsw128,
    X86Pandn128,
    X86Pcmpeqw128,
    X86Pcmpgtd128,
    X86Pavgb128,
    X86Pavgw128,
    X86Pminsw128,
    X86Pmaxsw128,
    // SSE4.1 extrema: `pminud`/`pmaxud`, `pminsd`/`pmaxsd`,
    // `pminsb`/`pmaxsb`.  None has an SSE2 encoding, so unlike the pair
    // above they are gated on `-msse4.1`.
    X86Pminud128,
    X86Pmaxud128,
    X86Pminsd128,
    X86Pmaxsd128,
    X86Pminsb128,
    X86Pmaxsb128,
    X86Pmulhuw128,
    X86Paddq128,
    X86Psubq128,
    X86Punpckldq128,
    X86Punpckhdq128,
    X86Punpcklqdq128,
    X86Punpckhqdq128,
    X86Setzero128,
    X86SetzeroPs128,
    X86Testz128,
    // AVX/AVX2 previously scalar
    X86Pmulld256,
    X86Psubd256,
    X86Paddq256,
    X86Psubq256,
    X86Pandn256,
    X86Pcmpeqd256,
    X86Pcmpeqq256,
    X86Pcmpgtd256,
    X86Pcmpgtq256,
    X86Extracti128,
    /// An integer constant the header passes to a wrapper, checked against
    /// `0..2^N` where the call is (`__builtin_lccc_imm{1,2,8}`). The value is
    /// the constant itself; a value the encoding does not hold is a diagnostic
    /// on the call, as GCC 16.2 gives for an `_mm512_permute_ps` immediate of 256.
    X86CheckedImmediate(u8),
    X86Setzero256,
    X86AddPs256,
    X86SubPs256,
    X86MulPs256,
    X86AddPd256,
    X86SubPd256,
    X86MulPd256,
    X86LoaduPs256,
    X86StoreuPs256,
    X86LoaduPd256,
    X86StoreuPd256,
    X86Permute2x128,
    X86Permute4x64,
    X86Pshufd256,
    X86Punpcklbw256,
    X86Punpckhbw256,
    X86Punpcklwd256,
    X86Punpckhwd256,
    X86Punpckldq256,
    X86Punpckhdq256,
    X86Punpcklqdq256,
    X86Punpckhqdq256,
    X86Pslldqi256,
    X86Psrldqi256,
    X86Psllqi256,
    X86Psrlqi256,
    X86Pmullw256,
    X86Pmulhw256,
    X86Pminsd256,
    X86Pmaxsd256,
    X86Pminsb256,
    X86Pmaxsb256,
    X86Pminud256,
    X86Pmaxud256,
    X86Pmaxuw128,
    X86Pminuw128,
    X86Pmaxuw256,
    X86Pminuw256,
    X86Pmaxsw256,
    X86Pminsw256,
    X86Pmovzxbw256,
    X86Pmovzxbd256,
    X86Pmovzxwd256,
    X86Pmovsxbw256,
    X86Pmovsxbd256,
    X86Pmovsxwd256,
    X86Psrawi256,
    X86Psradi256,
    X86Packssdw256,
    X86Packsswb256,
    X86Packuswb256,
    X86Phaddw256,
    X86Phaddd256,
    X86Phaddsw256,
    X86Phsubw256,
    X86Phsubd256,
    X86Phsubsw256,
    X86Pabsd256,
    X86Pmuludq256,
    /// __builtin_va_arg_pack(): used in always_inline fortification wrappers, returns 0
    VaArgPack,
    /// __builtin_thread_pointer(): returns the thread pointer (TLS base address)
    ThreadPointer,
}

impl BuiltinInfo {
    fn simple(libc_name: &str) -> Self {
        Self {
            kind: BuiltinKind::LibcAlias(libc_name.to_string()),
        }
    }

    /// The library builtin `name` of the prototype table: the library
    /// function is the name without the prefix (`__builtin___memcpy_chk` is
    /// `__memcpy_chk`).
    fn library(name: &str) -> Self {
        Self::simple(name.strip_prefix(LIBRARY_BUILTIN_PREFIX).unwrap_or(name))
    }

    fn identity() -> Self {
        Self {
            kind: BuiltinKind::Identity,
        }
    }

    fn constant_f128(bytes: [u8; 16]) -> Self {
        BuiltinInfo {
            kind: BuiltinKind::ConstantF128(bytes),
        }
    }

    fn constant_f64(val: f64) -> Self {
        Self {
            kind: BuiltinKind::ConstantF64(val),
        }
    }

    fn intrinsic(intr: BuiltinIntrinsic) -> Self {
        Self {
            kind: BuiltinKind::Intrinsic(intr),
        }
    }
}

/// Look up a function name and return its builtin info, if it's a known builtin.
pub fn resolve_builtin(name: &str) -> Option<&'static BuiltinInfo> {
    if let Some(info) = BUILTIN_MAP.get(name) {
        return Some(info);
    }
    // Generic SIMD family: __lccc_simd{128|256|512}_{i|ps|pd}_{mnemonic}
    // — prefix-registered (the mnemonic is part of the name).
    for prefix in [
        "__lccc_simd128_i_",
        "__lccc_simd128_ps_",
        "__lccc_simd128_pd_",
        "__lccc_simd256_i_",
        "__lccc_simd256_ps_",
        "__lccc_simd256_pd_",
        "__lccc_simd512_i_",
        "__lccc_simd512_ps_",
        "__lccc_simd512_pd_",
    ] {
        if name.starts_with(prefix) {
            return BUILTIN_MAP.get("__lccc_simd512_i");
        }
    }
    None
}

/// Check if a name is a known builtin function.
///
/// This includes both explicitly registered builtins (in BUILTIN_MAP) and
/// atomic/sync builtins that are handled by pattern matching in the IR lowering
/// code (expr_atomics.rs). The atomic builtins must be recognized here so that
/// sema does not emit "implicit declaration" warnings for them.
pub fn is_builtin(name: &str) -> bool {
    if BUILTIN_MAP.contains_key(name) {
        return true;
    }
    // Generic SIMD family prefix (mnemonic suffix in the name).
    if name.starts_with("__lccc_simd128_")
        || name.starts_with("__lccc_simd256_")
        || name.starts_with("__lccc_simd512_")
    {
        return true;
    }
    // Builtins handled by name in try_lower_builtin_call (before map lookup)
    if matches!(
        name,
        "__builtin_choose_expr" | "__builtin_unreachable" | "__builtin_trap"
    ) {
        return true;
    }
    // Atomic builtins handled by pattern matching in expr_atomics.rs
    is_atomic_builtin(name)
}

/// Check if a name is an atomic/sync builtin handled by the IR lowering code.
/// These are dispatched by name pattern in try_lower_atomic_builtin() and
/// classify_fetch_op()/classify_op_fetch() rather than through the BUILTIN_MAP.
fn is_atomic_builtin(name: &str) -> bool {
    // __atomic_* family (C11-style)
    if name.starts_with("__atomic_") {
        if matches!(
            name,
            "__atomic_fetch_add"
                | "__atomic_fetch_sub"
                | "__atomic_fetch_and"
                | "__atomic_fetch_or"
                | "__atomic_fetch_xor"
                | "__atomic_fetch_nand"
                | "__atomic_add_fetch"
                | "__atomic_sub_fetch"
                | "__atomic_and_fetch"
                | "__atomic_or_fetch"
                | "__atomic_xor_fetch"
                | "__atomic_nand_fetch"
                | "__atomic_exchange_n"
                | "__atomic_exchange"
                | "__atomic_compare_exchange_n"
                | "__atomic_compare_exchange"
                | "__atomic_load_n"
                | "__atomic_load"
                | "__atomic_store_n"
                | "__atomic_store"
                | "__atomic_test_and_set"
                | "__atomic_clear"
                | "__atomic_thread_fence"
                | "__atomic_signal_fence"
                | "__atomic_is_lock_free"
                | "__atomic_always_lock_free"
        ) {
            return true;
        }
        // Also recognize size-suffixed variants: __atomic_load_4, __atomic_store_2, etc.
        return normalize_atomic_size_suffix(name).is_some();
    }
    // __sync_* family (legacy GCC-style)
    // GCC also provides size-suffixed variants (e.g., __sync_fetch_and_add_4,
    // __sync_fetch_and_add_8) which are the actual library entry points.
    // Strip the _N suffix before matching.
    if name.starts_with("__sync_") {
        let base = strip_sync_size_suffix(name);
        return matches!(
            base,
            "__sync_fetch_and_add"
                | "__sync_fetch_and_sub"
                | "__sync_fetch_and_and"
                | "__sync_fetch_and_or"
                | "__sync_fetch_and_xor"
                | "__sync_fetch_and_nand"
                | "__sync_add_and_fetch"
                | "__sync_sub_and_fetch"
                | "__sync_and_and_fetch"
                | "__sync_or_and_fetch"
                | "__sync_xor_and_fetch"
                | "__sync_nand_and_fetch"
                | "__sync_val_compare_and_swap"
                | "__sync_bool_compare_and_swap"
                | "__sync_lock_test_and_set"
                | "__sync_lock_release"
                | "__sync_synchronize"
        );
    }
    false
}

/// Strip size suffix (_1, _2, _4, _8, _16) from GCC __sync_* builtin names.
/// E.g., "__sync_fetch_and_add_8" -> "__sync_fetch_and_add".
/// Returns the name unchanged if no suffix is present.
pub fn strip_sync_size_suffix(name: &str) -> &str {
    if let Some(base) = name
        .strip_suffix("_1")
        .or_else(|| name.strip_suffix("_2"))
        .or_else(|| name.strip_suffix("_4"))
        .or_else(|| name.strip_suffix("_8"))
        .or_else(|| name.strip_suffix("_16"))
    {
        base
    } else {
        name
    }
}

/// Normalize size-suffixed __atomic_* builtins to their canonical form.
/// GCC provides size-suffixed variants (e.g., __atomic_load_4, __atomic_store_2)
/// as libatomic entry points that are also recognized as compiler builtins.
/// These follow direct-value semantics (like __atomic_load_n, __atomic_store_n).
///
/// Returns Some(canonical_name) if a size suffix was stripped, None otherwise.
pub fn normalize_atomic_size_suffix(name: &str) -> Option<&'static str> {
    if !name.starts_with("__atomic_") {
        return None;
    }
    // Try to strip a size suffix
    let base = name
        .strip_suffix("_1")
        .or_else(|| name.strip_suffix("_2"))
        .or_else(|| name.strip_suffix("_4"))
        .or_else(|| name.strip_suffix("_8"))
        .or_else(|| name.strip_suffix("_16"))?;
    // Map to canonical _n variant for ops that have pointer-return vs direct-return distinction
    match base {
        "__atomic_load" => Some("__atomic_load_n"),
        "__atomic_store" => Some("__atomic_store_n"),
        "__atomic_exchange" => Some("__atomic_exchange_n"),
        "__atomic_compare_exchange" => Some("__atomic_compare_exchange_n"),
        // For fetch-op and op-fetch variants, base name is already correct
        "__atomic_fetch_add"
        | "__atomic_fetch_sub"
        | "__atomic_fetch_and"
        | "__atomic_fetch_or"
        | "__atomic_fetch_xor"
        | "__atomic_fetch_nand"
        | "__atomic_add_fetch"
        | "__atomic_sub_fetch"
        | "__atomic_and_fetch"
        | "__atomic_or_fetch"
        | "__atomic_xor_fetch"
        | "__atomic_nand_fetch" => {
            // Return the base name by matching it to a static str
            match base {
                "__atomic_fetch_add" => Some("__atomic_fetch_add"),
                "__atomic_fetch_sub" => Some("__atomic_fetch_sub"),
                "__atomic_fetch_and" => Some("__atomic_fetch_and"),
                "__atomic_fetch_or" => Some("__atomic_fetch_or"),
                "__atomic_fetch_xor" => Some("__atomic_fetch_xor"),
                "__atomic_fetch_nand" => Some("__atomic_fetch_nand"),
                "__atomic_add_fetch" => Some("__atomic_add_fetch"),
                "__atomic_sub_fetch" => Some("__atomic_sub_fetch"),
                "__atomic_and_fetch" => Some("__atomic_and_fetch"),
                "__atomic_or_fetch" => Some("__atomic_or_fetch"),
                "__atomic_xor_fetch" => Some("__atomic_xor_fetch"),
                "__atomic_nand_fetch" => Some("__atomic_nand_fetch"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The 128-bit stems of the VNNI dot products the compiler lowers by name
/// (`_mm_<stem>`, and `_mm256_<stem>` at 256 bits): AVX512-VNNI's four,
/// AVX-VNNI's `_avx` spellings of them, and the INT8 and INT16 families.
const X86_DOT_PRODUCT_STEMS: [&str; 24] = [
    "dpbssd_epi32",
    "dpbssds_epi32",
    "dpbsud_epi32",
    "dpbsuds_epi32",
    "dpbusd_avx_epi32",
    "dpbusd_epi32",
    "dpbusds_avx_epi32",
    "dpbusds_epi32",
    "dpbuud_epi32",
    "dpbuuds_epi32",
    "dpwssd_avx_epi32",
    "dpwssd_epi32",
    "dpwssds_avx_epi32",
    "dpwssds_epi32",
    "dpwsud_avx_epi32",
    "dpwsuds_avx_epi32",
    "dpwusd_avx_epi32",
    "dpwusd_epi32",
    "dpwusds_avx_epi32",
    "dpwusds_epi32",
    "dpwuud_avx_epi32",
    "dpwuud_epi32",
    "dpwuuds_avx_epi32",
    "dpwuuds_epi32",
];

/// lccc's own 128-bit vector builtins under `__builtin_ia32_` names that the
/// table generated from GCC's `i386-builtin.def` has no row for (GCC spells
/// most of them otherwise: its `pand` at 256 bits is
/// `__builtin_ia32_andsi256`). A call of one is the vector.
const X86_PRIVATE_VECTOR_BUILTINS_128: [&str; 11] = [
    "__builtin_ia32_extract128i256",
    "__builtin_ia32_extracti128",
    "__builtin_ia32_gf2p8affineinvqb",
    "__builtin_ia32_gf2p8affineqb",
    "__builtin_ia32_gf2p8mulb",
    "__builtin_ia32_set1_epi32",
    "__builtin_ia32_set1_epi8",
    "__builtin_ia32_vpdpbusd128",
    "__builtin_ia32_vpdpbusds128",
    "__builtin_ia32_vpdpwssd128",
    "__builtin_ia32_vpdpwssds128",
];

/// The 256-bit ones.
const X86_PRIVATE_VECTOR_BUILTINS_256: [&str; 11] = [
    "__builtin_ia32_insert128i256",
    "__builtin_ia32_vbroadcasti128",
    "__builtin_ia32_vpbroadcastb256",
    "__builtin_ia32_vpbroadcastd256",
    "__builtin_ia32_vpbroadcastq256",
    "__builtin_ia32_vpbroadcastw256",
    "__builtin_ia32_vpdpbusd256",
    "__builtin_ia32_vpdpbusds256",
    "__builtin_ia32_vpdpwssd256",
    "__builtin_ia32_vpdpwssds256",
    "__builtin_ia32_vzextsi128_si256",
];

/// lccc's own vector builtins whose call is the ADDRESS of the result: the
/// headers write `__CCC_M128I_FROM_BUILTIN(call)`, which is
/// `*(__m128i *)(call)`. That convention is older than the typed one above
/// and these are the names that still have it.
const X86_PRIVATE_POINTER_BUILTINS: [&str; 14] = [
    "__builtin_ia32_aesdec256",
    "__builtin_ia32_aesdeclast256",
    "__builtin_ia32_aesenc256",
    "__builtin_ia32_aesenclast256",
    "__builtin_ia32_cvtsi32si128",
    "__builtin_ia32_loadldi128",
    "__builtin_ia32_pinsrb128",
    "__builtin_ia32_pinsrd128",
    "__builtin_ia32_pinsrq128",
    "__builtin_ia32_pinsrw128",
    "__builtin_ia32_pshufd128",
    "__builtin_ia32_pshufhw128",
    "__builtin_ia32_pshuflw128",
    "__builtin_ia32_vpclmulqdq256",
];

/// The type of a call of an x86 vector builtin that nothing else types.
///
/// A call is typed by the declaration in scope, and most public names have
/// one: `_mm_add_epi8` is an inline function of a header. A GNU builtin is
/// typed by the table generated from GCC's own (`x86_builtin_types`). Two
/// kinds of name fall between:
///
/// * a public name the compiler lowers itself and no lccc header declares:
///   the wrapper was a scalar loop and was taken out when the name became
///   the instruction (`_mm_sll_epi16`), or the family never had a header
///   (VNNI, GFNI);
/// * a builtin of lccc's own under a `__builtin_ia32_` name the generated
///   table does not have (`__builtin_ia32_pshufd128`).
///
/// Without a row here such a call is the implicit `int` -- and its value is
/// the address of a 16- or 32-byte result. Stored into an `__m128i` variable
/// that happens to work, and so did every test. Returned, passed on or
/// measured, it is wrong code:
///
/// ```c
/// __m128i f(__m128i a, __m128i n) { return _mm_sll_epi16(a, n); }
/// ```
///
/// returned the address of the shifted vector, and `sizeof` of the call was 8.
///
/// A row is one of two types, by what the name's callers do with the call.
/// Where the call is the vector, it is `__m128i` or `__m256i` by the width:
/// the header type of the public names, and what lccc's headers convert the
/// private ones from (every one is an integer vector). Where the header
/// dereferences the call (`X86_PRIVATE_POINTER_BUILTINS`), it is `void *`,
/// which is what that convention always meant and the `int` only resembled.
///
/// A row that is missing, or of the wrong kind, is no longer wrong code: the
/// lowering refuses a vector builtin whose call is neither typed at the width
/// it yields nor a pointer (`mistyped_x86_vector_call`), and a header that
/// no longer compiles is what the intrinsic census counts. The gate
/// `scripts/x86_intrinsic_types.py` holds every intrinsic lccc has to the
/// type GCC 16.2's headers give it.
pub fn x86_vector_builtin_ctype(name: &str) -> Option<CType> {
    if X86_PRIVATE_POINTER_BUILTINS.contains(&name) {
        return Some(CType::Pointer(Box::new(CType::Void), PtrQuals::GENERIC));
    }
    let bytes = if X86_PRIVATE_VECTOR_BUILTINS_128.contains(&name) {
        16
    } else if X86_PRIVATE_VECTOR_BUILTINS_256.contains(&name) {
        32
    } else if let Some(stem) = name.strip_prefix("_mm256_") {
        (X86_DOT_PRODUCT_STEMS.contains(&stem)
            || matches!(stem, "cmpgt_epi8" | "bslli_epi128" | "bsrli_epi128"))
        .then_some(32)?
    } else {
        let stem = name.strip_prefix("_mm_")?;
        (X86_DOT_PRODUCT_STEMS.contains(&stem)
            || matches!(
                stem,
                "sll_epi16"
                    | "sll_epi32"
                    | "sll_epi64"
                    | "srl_epi16"
                    | "srl_epi32"
                    | "srl_epi64"
                    | "sra_epi16"
                    | "sra_epi32"
                    | "avg_epu16"
                    | "mul_epi32"
                    | "gf2p8mul_epi8"
                    | "gf2p8affine_epi64_epi8"
                    | "gf2p8affineinv_epi64_epi8"
            ))
        .then_some(16)?
    };
    Some(CType::Vector(Box::new(CType::LongLong), bytes))
}

/// The GNU complex constructor preserves the component format; it does not
/// perform the usual arithmetic conversions between its two arguments.
/// Extended formats without a corresponding complex CType are not guessed.
pub(crate) fn complex_constructor_type(component: &CType) -> Option<CType> {
    match component {
        CType::Float => Some(CType::ComplexFloat),
        CType::Double => Some(CType::ComplexDouble),
        CType::LongDouble => Some(CType::ComplexLongDouble),
        _ => None,
    }
}

/// Every name the builtin table knows: for the tests that hold another table
/// to it.
#[cfg(test)]
pub(crate) fn registered_builtin_names() -> impl Iterator<Item = &'static str> {
    BUILTIN_MAP.keys().copied()
}

/// The type of a call of a builtin that is a function of the C library or
/// one of the GCC compatibility builtins added for the GCC 17-git C-torture
/// compile leg. Both `ExprTypeChecker::builtin_return_ctype` and the IR
/// lowerer's `get_c2y_builtin_ctype` call this function, so the C-level
/// type and the IR-level type can never drift apart (a drift here would make
/// `sizeof(__builtin_memcmp_eq(...))` disagree with the emitted register
/// width, i.e. a silent miscompile).
///
/// A library builtin has the result of GCC's prototype
/// (`libc_builtin_prototype`): `__builtin_strlen` is a `size_t`,
/// `__builtin_strchr` a `char *`. The rows written out here are the names
/// that table cannot have: the library functions under their own names, and
/// builtins GCC gives no type as a value.
pub fn gcc_compat_builtin_ctype(name: &str) -> Option<CType> {
    use crate::common::types::{CType, PtrQuals};
    if let Some(prototype) = libc_builtin_prototype(name) {
        return Some(prototype.result.ctype());
    }
    let void_ptr = || CType::Pointer(Box::new(CType::Void), PtrQuals::GENERIC);
    let char_ptr = || CType::Pointer(Box::new(CType::Char), PtrQuals::GENERIC);
    match name {
        "bcmp" | "__builtin_memcmp_eq" => Some(CType::Int),
        "__builtin_stack_restore" => Some(CType::Void),
        "strdup" | "strndup" => Some(char_ptr()),
        "__builtin_stack_save" => Some(void_ptr()),
        "__builtin_cexpi" => Some(CType::ComplexDouble),
        _ => None,
    }
}

/// The spelling every library builtin starts with.
const LIBRARY_BUILTIN_PREFIX: &str = "__builtin_";

/// GCC's prototype of the library builtin spelled `name`
/// (`__builtin_strchr`: `char *(const char *, int)`), whatever lowers it.
///
/// A builtin carries its prototype: `__builtin_sqrt(n)` converts an `int` to
/// `double` whether or not `<math.h>` was included, and
/// `__builtin_strlen(s)` is a `size_t`. The table is measured from GCC
/// (`scripts/gen_libc_builtin_types.py`), so a builtin cannot be registered
/// without its types: three hand-written lists used to say what they could
/// (the results of some, the `size_t` parameters of others), and every row
/// one of them lacked was a miscompiled call.
pub(crate) fn libc_builtin_prototype(name: &str) -> Option<&'static LibcPrototype> {
    if !name.starts_with(LIBRARY_BUILTIN_PREFIX) {
        return None;
    }
    super::libc_builtin_types::libc_builtin_prototype(name)
}

/// The library function and the prototype of a builtin that is lowered as a
/// call of that function (`__builtin_strchr`: `strchr`); `None` for a
/// builtin with a lowering of its own (`__builtin_alloca`) and for
/// everything that is no library builtin.
pub(crate) fn library_alias(name: &str) -> Option<(&'static str, &'static LibcPrototype)> {
    let prototype = libc_builtin_prototype(name)?;
    match &BUILTIN_MAP.get(name)?.kind {
        BuiltinKind::LibcAlias(libc_name) => Some((libc_name.as_str(), prototype)),
        _ => None,
    }
}

#[cfg(test)]
mod library_builtin_tests {
    use super::{
        BUILTIN_MAP, BuiltinKind, LibcType, libc_builtin_names, libc_builtin_prototype,
        library_alias,
    };

    /// No alias without a prototype: the call would have no types.
    #[test]
    fn every_library_alias_has_a_prototype() {
        let mut aliases = 0;
        for (name, info) in BUILTIN_MAP.iter() {
            if matches!(info.kind, BuiltinKind::LibcAlias(_)) {
                aliases += 1;
                assert!(
                    libc_builtin_prototype(name).is_some(),
                    "{name} is a library alias GCC's table has no prototype for; \
                     add the candidate to scripts/gen_libc_builtin_types.py"
                );
            }
        }
        assert!(aliases > 380, "{aliases} library aliases");
    }

    /// Every builtin of the table is one lccc knows.
    #[test]
    fn every_prototype_is_registered() {
        let mut previous = "";
        for name in libc_builtin_names() {
            assert!(
                previous < name,
                "{previous} before {name}: the search needs the order"
            );
            previous = name;
            assert!(BUILTIN_MAP.contains_key(name), "{name} is not registered");
        }
    }

    #[test]
    fn the_library_function_is_the_name_without_the_prefix() {
        for (builtin, function) in [
            ("__builtin_tan", "tan"),
            ("__builtin_strnlen", "strnlen"),
            ("__builtin___memcpy_chk", "__memcpy_chk"),
            ("__builtin___dprintf_chk", "__dprintf_chk"),
            ("__builtin_memcpy", "memcpy"),
            // Written out by name: the soft-float routines of libgcc.
            ("__builtin_fabsf128", "__fabstf2"),
        ] {
            assert_eq!(
                library_alias(builtin).map(|a| a.0),
                Some(function),
                "{builtin}"
            );
        }
        // Typed by the table, lowered by lccc itself.
        for builtin in [
            "__builtin_alloca",
            "__builtin_creal",
            "__builtin_ffs",
            "__builtin_nan",
        ] {
            assert!(libc_builtin_prototype(builtin).is_some(), "{builtin}");
            assert!(library_alias(builtin).is_none(), "{builtin}");
        }
        for other in [
            "strlen",
            "__builtin_popcount",
            "__builtin_expect",
            "_mm_add_ps",
            "",
        ] {
            assert!(libc_builtin_prototype(other).is_none(), "{other}");
        }
    }

    /// GCC's verdict on a call with the wrong number of arguments is
    /// measured on its own (`scripts/check_libc_builtin_arity.py`: the
    /// diagnostics of calls with 0 to 10 arguments), and says what the
    /// prototypes say: two measurements, one answer.
    #[test]
    fn the_arity_table_agrees_with_the_prototypes() {
        use crate::frontend::sema::libc_builtin_arity::libc_builtin_arity;
        let mut measured = 0;
        for name in libc_builtin_names() {
            let prototype = libc_builtin_prototype(name).expect(name);
            if let Some(arity) = libc_builtin_arity(name) {
                measured += 1;
                assert_eq!(
                    (arity.min_args, arity.variadic),
                    (prototype.parameters.len(), prototype.variadic),
                    "{name}"
                );
            }
        }
        // All but lccc's own two (`__builtin_dprintf` and its checked twin).
        assert!(measured + 2 >= libc_builtin_names().count(), "{measured}");
    }

    /// `const` on what a parameter points to is GCC's: an argument is
    /// judged against it.
    #[test]
    fn pointer_parameters_carry_their_qualifier() {
        use crate::common::types::{CType, PtrQuals};
        let cvr = |ty: LibcType| match ty.ctype() {
            CType::Pointer(_, quals) => quals.cvr(),
            other => panic!("{other:?}"),
        };
        assert_eq!(cvr(LibcType::CharPtr), Some(0));
        assert_eq!(cvr(LibcType::ConstCharPtr), Some(PtrQuals::CONST));
        assert_eq!(cvr(LibcType::VoidPtr), Some(0));
        assert_eq!(cvr(LibcType::ConstVoidPtr), Some(PtrQuals::CONST));
        assert_eq!(cvr(LibcType::CharPtrConstPtr), Some(PtrQuals::CONST));
        // A `va_list` parameter is the target's: an array is adjusted to a
        // pointer to its element, anything else is passed as it is.
        let tag = CType::Int;
        let array = CType::Array(Box::new(tag.clone()), Some(1));
        assert_eq!(
            LibcType::VaList.parameter_ctype(Some(&array)),
            CType::Pointer(Box::new(tag), PtrQuals::GENERIC)
        );
        let pointer = CType::Pointer(Box::new(CType::Void), PtrQuals::GENERIC);
        assert_eq!(LibcType::VaList.parameter_ctype(Some(&pointer)), pointer);
        assert_eq!(LibcType::Int.parameter_ctype(Some(&array)), CType::Int);
    }

    /// The rows the defects were: measured from GCC 16.2.
    #[test]
    fn prototypes_are_gcc_s() {
        use LibcType::*;
        let row = |name: &str| {
            let p = libc_builtin_prototype(name).unwrap_or_else(|| panic!("{name}"));
            (p.result, p.parameters.to_vec(), p.variadic, p.noreturn)
        };
        assert_eq!(row("__builtin_sqrt"), (Double, vec![Double], false, false));
        assert_eq!(
            row("__builtin_ldexpf"),
            (Float, vec![Float, Int], false, false)
        );
        assert_eq!(
            row("__builtin_strlen"),
            (Size, vec![ConstCharPtr], false, false)
        );
        assert_eq!(
            row("__builtin_strchr"),
            (CharPtr, vec![ConstCharPtr, Int], false, false)
        );
        assert_eq!(
            row("__builtin_memset"),
            (VoidPtr, vec![VoidPtr, Int, Size], false, false)
        );
        assert_eq!(
            row("__builtin_printf"),
            (Int, vec![ConstCharPtr], true, false)
        );
        assert_eq!(
            row("__builtin___snprintf_chk"),
            (
                Int,
                vec![CharPtr, Size, Int, Size, ConstCharPtr],
                true,
                false
            )
        );
        assert_eq!(
            row("__builtin_vsnprintf"),
            (Int, vec![CharPtr, Size, ConstCharPtr, VaList], false, false)
        );
        assert_eq!(row("__builtin_abort"), (Void, vec![], false, true));
        assert_eq!(row("__builtin_exit"), (Void, vec![Int], false, true));
        assert_eq!(
            row("__builtin_cabs"),
            (Double, vec![ComplexDouble], false, false)
        );
        assert_eq!(row("__builtin_lround"), (Long, vec![Double], false, false));
        assert_eq!(
            row("__builtin_imaxabs"),
            (IntMax, vec![IntMax], false, false)
        );
    }
}

#[cfg(test)]
mod gcc17_torture_builtin_tests {
    use super::{BuiltinKind, gcc_compat_builtin_ctype, is_builtin, resolve_builtin};
    use crate::common::types::CType;

    /// Every GNU builtin spelled by the GCC 17-git C-torture compile leg must
    /// be registered (otherwise sema emits "implicit declaration" and the
    /// linker sees a literal __builtin_* symbol) and must have a CType.
    #[test]
    fn torture_builtins_are_registered_and_typed() {
        for name in [
            "__builtin_bcmp",
            "__builtin_bzero",
            "__builtin_strdup",
            "__builtin_strndup",
            "__builtin_ilogb",
            "__builtin_modf",
            "__builtin_modff",
            "__builtin_memcmp_eq",
            "__builtin_stack_save",
            "__builtin_stack_restore",
            "__builtin_cexpi",
            "__builtin_cpow",
            "__builtin_strncasecmp",
            "__builtin_bcopy",
        ] {
            assert!(is_builtin(name), "{name} is not registered");
            assert!(resolve_builtin(name).is_some(), "{name} has no info");
            assert!(
                gcc_compat_builtin_ctype(name).is_some(),
                "{name} has no shared return CType"
            );
        }
    }

    #[test]
    fn four_builtins_are_intrinsics_not_libc_aliases() {
        for name in [
            "__builtin_memcmp_eq",
            "__builtin_stack_save",
            "__builtin_stack_restore",
            "__builtin_cexpi",
        ] {
            assert!(
                matches!(
                    resolve_builtin(name).map(|b| &b.kind),
                    Some(BuiltinKind::Intrinsic(_))
                ),
                "{name} must not forward to a libc symbol"
            );
        }
        for name in [
            "__builtin_bcmp",
            "__builtin_bzero",
            "__builtin_modff",
            "__builtin_strncasecmp",
            "__builtin_bcopy",
            "__builtin_cpow",
        ] {
            assert!(
                matches!(
                    resolve_builtin(name).map(|b| &b.kind),
                    Some(BuiltinKind::LibcAlias(_))
                ),
                "{name} must forward to libc"
            );
        }
    }

    #[test]
    fn return_types_match_gcc_16_2() {
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_memcmp_eq"),
            Some(CType::Int)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_ilogb"),
            Some(CType::Int)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_modff"),
            Some(CType::Float)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_modf"),
            Some(CType::Double)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_cexpi"),
            Some(CType::ComplexDouble)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_bzero"),
            Some(CType::Void)
        );
        assert_eq!(gcc_compat_builtin_ctype("strlen"), None);
        // The rows a hand-written list lacked, each one a miscompiled call:
        // the result was an `int`.
        let char_ptr = CType::Pointer(
            Box::new(CType::Char),
            crate::common::types::PtrQuals::GENERIC,
        );
        for name in [
            "__builtin_strchr",
            "__builtin_strrchr",
            "__builtin_strstr",
            "__builtin_strpbrk",
            "__builtin_strcpy",
            "__builtin_strncpy",
            "__builtin_strcat",
            "__builtin_stpcpy",
        ] {
            assert_eq!(
                gcc_compat_builtin_ctype(name).as_ref(),
                Some(&char_ptr),
                "{name}"
            );
        }
        let size = if crate::common::types::target_is_32bit() {
            CType::UInt
        } else {
            CType::ULong
        };
        for name in ["__builtin_strlen", "__builtin_strspn", "__builtin_strcspn"] {
            assert_eq!(
                gcc_compat_builtin_ctype(name).as_ref(),
                Some(&size),
                "{name}"
            );
        }
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_ldexpf"),
            Some(CType::Float)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_tan"),
            Some(CType::Double)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_lround"),
            Some(CType::Long)
        );
        assert_eq!(
            gcc_compat_builtin_ctype("__builtin_cexp"),
            Some(CType::ComplexDouble)
        );
    }
}

#[cfg(test)]
mod x86_vector_builtin_type_tests {
    use super::{
        BuiltinKind, X86_DOT_PRODUCT_STEMS, X86_PRIVATE_POINTER_BUILTINS,
        X86_PRIVATE_VECTOR_BUILTINS_128, X86_PRIVATE_VECTOR_BUILTINS_256, registered_builtin_names,
        resolve_builtin, x86_vector_builtin_ctype,
    };
    use crate::common::types::{CType, PtrQuals};

    fn vector(bytes: usize) -> Option<CType> {
        Some(CType::Vector(Box::new(CType::LongLong), bytes))
    }

    /// The names a program writes: `__m128i` at 128 bits, `__m256i` at 256.
    #[test]
    fn public_names_without_a_header_have_the_header_type() {
        for name in [
            "_mm_sll_epi16",
            "_mm_sll_epi32",
            "_mm_sll_epi64",
            "_mm_srl_epi16",
            "_mm_srl_epi32",
            "_mm_srl_epi64",
            "_mm_sra_epi16",
            "_mm_sra_epi32",
            "_mm_avg_epu16",
            "_mm_mul_epi32",
            "_mm_gf2p8mul_epi8",
            "_mm_gf2p8affine_epi64_epi8",
            "_mm_gf2p8affineinv_epi64_epi8",
        ] {
            assert_eq!(x86_vector_builtin_ctype(name), vector(16), "{name}");
        }
        for name in [
            "_mm256_cmpgt_epi8",
            "_mm256_bslli_epi128",
            "_mm256_bsrli_epi128",
        ] {
            assert_eq!(x86_vector_builtin_ctype(name), vector(32), "{name}");
        }
        for stem in X86_DOT_PRODUCT_STEMS {
            assert_eq!(
                x86_vector_builtin_ctype(&format!("_mm_{stem}")),
                vector(16),
                "{stem}"
            );
            assert_eq!(
                x86_vector_builtin_ctype(&format!("_mm256_{stem}")),
                vector(32),
                "{stem}"
            );
        }
    }

    /// A stem is listed for its own width only, and a name a header or the
    /// generated table types is not listed here: one owner per name.
    #[test]
    fn the_table_answers_only_for_its_own_names() {
        for name in [
            // The other width of a listed stem.
            "_mm256_sll_epi16",
            "_mm256_avg_epu16",
            "_mm_cmpgt_epi8",
            "_mm_bslli_epi128",
            // Declared by a header.
            "_mm_add_epi8",
            "_mm256_add_epi8",
            // Typed by GCC's own table.
            "__builtin_ia32_paddb128",
            "__builtin_ia32_psllw128",
            // A scalar result.
            "__builtin_ia32_pextrq128",
            // Not x86 vector builtins at all.
            "_mm512_dpbusd_epi32",
            "_mm_",
            "__builtin_popcount",
            "",
        ] {
            assert_eq!(x86_vector_builtin_ctype(name), None, "{name}");
        }
    }

    #[test]
    fn private_names_are_typed_by_their_width() {
        for name in X86_PRIVATE_VECTOR_BUILTINS_128 {
            assert_eq!(x86_vector_builtin_ctype(name), vector(16), "{name}");
        }
        for name in X86_PRIVATE_VECTOR_BUILTINS_256 {
            assert_eq!(x86_vector_builtin_ctype(name), vector(32), "{name}");
        }
    }

    /// The names a header dereferences are pointers, and in no other list:
    /// `*(__m128i *)(call)` of a call typed as the vector reads eight bytes
    /// of the vector as an address.
    #[test]
    fn dereferenced_names_are_pointers() {
        for name in X86_PRIVATE_POINTER_BUILTINS {
            assert_eq!(
                x86_vector_builtin_ctype(name),
                Some(CType::Pointer(Box::new(CType::Void), PtrQuals::GENERIC)),
                "{name}"
            );
            assert!(!X86_PRIVATE_VECTOR_BUILTINS_128.contains(&name), "{name}");
            assert!(!X86_PRIVATE_VECTOR_BUILTINS_256.contains(&name), "{name}");
        }
    }

    /// A row for a name the compiler does not lower is a typo: every row
    /// names a registered intrinsic.
    #[test]
    fn every_row_names_a_registered_intrinsic() {
        let mut rows: Vec<String> = X86_PRIVATE_VECTOR_BUILTINS_128
            .iter()
            .chain(&X86_PRIVATE_VECTOR_BUILTINS_256)
            .chain(&X86_PRIVATE_POINTER_BUILTINS)
            .map(|name| (*name).to_string())
            .collect();
        for stem in X86_DOT_PRODUCT_STEMS {
            rows.push(format!("_mm_{stem}"));
            rows.push(format!("_mm256_{stem}"));
        }
        for name in &rows {
            assert!(
                matches!(
                    resolve_builtin(name).map(|info| &info.kind),
                    Some(BuiltinKind::Intrinsic(_))
                ),
                "{name} is not a registered intrinsic"
            );
        }
        // And the sorted lists hold no name twice.
        for list in [
            &X86_PRIVATE_VECTOR_BUILTINS_128[..],
            &X86_PRIVATE_VECTOR_BUILTINS_256[..],
            &X86_PRIVATE_POINTER_BUILTINS[..],
            &X86_DOT_PRODUCT_STEMS[..],
        ] {
            assert!(list.windows(2).all(|pair| pair[0] < pair[1]), "{list:?}");
        }
    }

    /// Every row is needed: a registered name the table lists is one the
    /// generated GNU table does not type (a name with two owners would hide
    /// a disagreement between them).
    #[test]
    fn no_row_shadows_the_generated_table() {
        for name in registered_builtin_names() {
            if x86_vector_builtin_ctype(name).is_some() {
                assert_eq!(
                    crate::common::x86_builtin_types::result_type(name),
                    None,
                    "{name} is typed twice"
                );
            }
        }
    }
}
