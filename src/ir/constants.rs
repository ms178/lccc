/// IR constants: numeric literal representations used throughout the compiler.
///
/// `IrConst` represents compile-time constant values (integers, floats, zero).
/// `ConstHashKey` provides a hashable wrapper using bit patterns for floats.
///
/// Float encoding utilities (`f64_to_f128_bytes`, `f64_to_x87_bytes`) convert
/// between Rust f64 and target-specific long double formats.
use crate::common::types::IrType;

/// IR constants.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IrConst {
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    /// 128-bit integer constant (signed or unsigned, stored as i128).
    I128(i128),
    F32(f32),
    F64(f64),
    /// _Decimal32 BID bit pattern (C23 decimal floating point constant).
    D32(u32),
    /// _Decimal64 BID bit pattern.
    D64(u64),
    /// Long double constant with full precision.
    /// - `f64`: approximate value for computations (lossy, 52-bit mantissa).
    /// - `[u8; 16]`: IEEE 754 binary128 (f128) bytes with full 112-bit mantissa precision.
    ///   For ARM64/RISC-V, these bytes are used directly for data emission.
    ///   For x86, they are converted to x87 80-bit format at emission time.
    LongDouble(f64, [u8; 16]),
    Zero,
}

/// Hashable representation of IR constants, using bit patterns for floats.
/// This allows constants to be used as HashMap keys for value numbering.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConstHashKey {
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    F32(u32),
    F64(u64),
    D32(u32),
    D64(u64),
    LongDouble([u8; 16]),
    Zero,
}

/// Convert an f64 value to IEEE 754 binary128 (quad-precision) encoding (16 bytes, little-endian).
/// Quad format: 1 sign bit, 15 exponent bits (bias 16383), 112 mantissa bits (implicit leading 1).
/// This is used for long double on AArch64 and RISC-V.
pub fn f64_to_f128_bytes(val: f64) -> [u8; 16] {
    let bits = val.to_bits();
    let sign = (bits >> 63) & 1;
    let exp11 = ((bits >> 52) & 0x7FF) as i64;
    let mantissa52 = bits & 0x000F_FFFF_FFFF_FFFF;

    if exp11 == 0 && mantissa52 == 0 {
        // Zero (positive or negative)
        let mut bytes = [0u8; 16];
        if sign == 1 {
            bytes[15] = 0x80; // sign bit in MSB
        }
        return bytes;
    }

    if exp11 == 0x7FF {
        // Infinity or NaN
        let exp15: u16 = 0x7FFF;
        if mantissa52 == 0 {
            // Infinity
            let mut bytes = [0u8; 16];
            bytes[14] = (exp15 & 0xFF) as u8;
            bytes[15] = ((exp15 >> 8) as u8) | ((sign as u8) << 7);
            return bytes;
        } else {
            // NaN - set high mantissa bit
            let mut bytes = [0u8; 16];
            bytes[13] = 0x80; // quiet NaN bit
            bytes[14] = (exp15 & 0xFF) as u8;
            bytes[15] = ((exp15 >> 8) as u8) | ((sign as u8) << 7);
            return bytes;
        }
    }

    // Subnormal f64 (exp11 == 0 with a non-zero mantissa) has NO implicit
    // integer bit, so it cannot fall into the normal path below: that path
    // would re-bias the exponent as if the value were ~2^-1023 and fabricate
    // a leading 1, mis-scoping the result by up to 2^52. Handle it first.
    //
    // `common::long_double::f64_normalize_significand` is the single, tested
    // implementation of that renormalization; it returns the 53-bit
    // significand with its leading bit at position 52 plus the matching
    // unbiased exponent, so the layout arithmetic below is unchanged.
    if exp11 == 0 {
        let (neg, significand53, e) = crate::common::long_double::f64_normalize_significand(val);
        let exp15 = (e + 16383) as u16;
        // `significand53` has its leading bit at position 52, so `<< 60` puts
        // it at 112 — which is the *lowest exponent bit*, not a mantissa bit.
        // Mask it off: bit 112 is the f128 integer bit and is not stored.
        let mantissa112: u128 = ((significand53 as u128) << 60) & ((1u128 << 112) - 1);
        let sign_bit: u128 = if neg { 1u128 << 127 } else { 0 };
        return (sign_bit | ((exp15 as u128) << 112) | mantissa112).to_le_bytes();
    }

    // Normal number
    // f64 exponent bias is 1023, f128 exponent bias is 16383
    let exp15 = (exp11 - 1023 + 16383) as u16;
    // f64 has 52-bit mantissa (implicit 1.), f128 has 112-bit mantissa (implicit 1.)
    // Shift the 52-bit mantissa to the top of the 112-bit mantissa field:
    // mantissa112 = mantissa52 << (112 - 52) = mantissa52 << 60
    // The 112-bit mantissa occupies bits [0..111] of the 128-bit value
    // Layout (little-endian): bytes[0..13] = mantissa (112 bits = 14 bytes),
    //   bytes[14..15] = exponent[0..14] (15 bits) + sign (1 bit)
    // But actually: the quad format is:
    //   bit 127 = sign, bits [112..126] = exponent (15 bits), bits [0..111] = mantissa
    // In little-endian u128:
    let mantissa112: u128 = (mantissa52 as u128) << 60;
    let exp_sign: u128 = ((exp15 as u128) << 112) | ((sign as u128) << 127);
    let val128 = mantissa112 | exp_sign;
    val128.to_le_bytes()
}

/// Convert an f64 value to x87 80-bit extended precision encoding (10 bytes, little-endian).
/// x87 format: 1 sign bit, 15 exponent bits (bias 16383), 64 mantissa bits (explicit integer bit).
/// Used for long double on x86-64.
pub fn f64_to_x87_bytes(val: f64) -> [u8; 10] {
    let bits = val.to_bits();
    let sign = (bits >> 63) & 1;
    let exp11 = ((bits >> 52) & 0x7FF) as i64;
    let mantissa52 = bits & 0x000F_FFFF_FFFF_FFFF;

    if exp11 == 0 && mantissa52 == 0 {
        // Zero
        let mut bytes = [0u8; 10];
        if sign == 1 {
            bytes[9] = 0x80;
        }
        return bytes;
    }

    if exp11 == 0x7FF {
        // Infinity or NaN
        if mantissa52 == 0 {
            // Infinity
            let mut bytes = [0u8; 10];
            bytes[7] = 0x80; // integer bit set, mantissa = 0
            let exp15: u16 = 0x7FFF;
            bytes[8] = (exp15 & 0xFF) as u8;
            bytes[9] = ((exp15 >> 8) as u8) | ((sign as u8) << 7);
            return bytes;
        } else {
            // NaN
            let mut bytes = [0xFFu8; 10];
            bytes[8] = 0xFF;
            bytes[9] = 0x7F | ((sign as u8) << 7);
            return bytes;
        }
    }

    // Subnormal f64 (exp11 == 0 with a non-zero mantissa) has NO implicit
    // integer bit. The normal path below would fabricate one (`1 << 63`) and
    // re-bias the exponent as if the value were ~2^-1023 instead of ~2^-1074,
    // mis-scoping the result by up to 2^52. Handle it first via the shared,
    // tested renormalization helper.
    if exp11 == 0 {
        let (neg, significand53, e) = crate::common::long_double::f64_normalize_significand(val);
        let exp15 = (e + 16383) as u16;
        let mantissa64 = significand53 << 11; // 63 - 52 = 11
        let mut bytes = [0u8; 10];
        bytes[..8].copy_from_slice(&mantissa64.to_le_bytes());
        bytes[8] = (exp15 & 0xFF) as u8;
        bytes[9] = ((exp15 >> 8) as u8) | ((neg as u8) << 7);
        return bytes;
    }

    // Normal number
    // f64 exponent bias is 1023, x87 exponent bias is 16383
    let exp15 = (exp11 - 1023 + 16383) as u16;
    // f64 has 52-bit mantissa (implicit 1.), x87 has 64-bit mantissa (explicit 1.)
    // Shift mantissa: 52 bits -> 63 bits (bottom), then set bit 63 (integer bit)
    let mantissa64 = (1u64 << 63) | (mantissa52 << 11);

    let mut bytes = [0u8; 10];
    // Bytes 0..7: mantissa (64 bits, little-endian)
    bytes[..8].copy_from_slice(&mantissa64.to_le_bytes());
    // Bytes 8..9: exponent (15 bits) + sign (1 bit)
    bytes[8] = (exp15 & 0xFF) as u8;
    bytes[9] = ((exp15 >> 8) as u8) | ((sign as u8) << 7);
    bytes
}

impl IrConst {
    /// Returns true if this constant is zero (integer or float).
    pub fn is_zero(&self) -> bool {
        match self {
            IrConst::I8(0)
            | IrConst::I16(0)
            | IrConst::I32(0)
            | IrConst::I64(0)
            | IrConst::I128(0) => true,
            IrConst::F32(v) => *v == 0.0,
            IrConst::F64(v) => *v == 0.0,
            // The approximation may underflow while the binary128 payload is
            // nonzero. Mask only the sign bit: both zeros compare equal to 0,
            // while every subnormal, normal, infinity and NaN is nonzero.
            IrConst::LongDouble(_, bytes) => (u128::from_le_bytes(*bytes) << 1) == 0,
            // C23 decimals: BID-decoded truthiness (+0 == -0 in any
            // quantum; Inf/NaN nonzero). Powers branch/logical folding
            // over decimal constants. `_Decimal128` and `_Float128` ride
            // I128, whose bits alone cannot answer (-0.0DL and -0.0Q have
            // nonzero bits): C-level folders must ask
            // `common::const_eval::const_truth` with the C type.
            IrConst::D32(v) => crate::common::decimal::bid32_is_zero(*v),
            IrConst::D64(v) => crate::common::decimal::bid64_is_zero(*v),
            IrConst::Zero => true,
            _ => false,
        }
    }

    /// Whether every BYTE of this constant's object representation is zero —
    /// the predicate a data emitter needs before collapsing a value into
    /// `.zero N`.
    ///
    /// Deliberately NOT [`IrConst::is_zero`]: that answers "compares equal to
    /// zero" (C truthiness), which is the right question for the simplifier
    /// and for comparison lowering, and under which `-0.0 == 0.0` is true.
    /// Emitting a `-0.0f` array element as `.zero 4` drops the sign bit, and
    /// every IEEE sign-sensitive consumer then observes the wrong value:
    /// `1/x` yields `+inf` instead of `-inf`, `signbit`/`copysign` invert,
    /// and MINPS/MAXPS lane selection changes. Integers have a single zero
    /// encoding so the two predicates agree there; floats differ exactly on
    /// negative zero.
    pub fn is_all_zero_bits(&self) -> bool {
        match self {
            IrConst::F32(v) => v.to_bits() == 0,
            IrConst::F64(v) => v.to_bits() == 0,
            IrConst::D32(bits) => *bits == 0,
            IrConst::D64(bits) => *bits == 0,
            IrConst::LongDouble(_, bytes) => bytes.iter().all(|b| *b == 0),
            other => other.is_zero(),
        }
    }

    /// Create a LongDouble constant from an f64 value (low precision - bytes derived from f64).
    /// Use this when no full-precision source text is available.
    pub fn long_double(v: f64) -> IrConst {
        IrConst::LongDouble(v, crate::common::long_double::f64_to_f128_bytes_lossless(v))
    }

    /// Create a LongDouble constant with full-precision f128 bytes.
    pub fn long_double_with_bytes(v: f64, bytes: [u8; 16]) -> IrConst {
        IrConst::LongDouble(v, bytes)
    }

    /// Create a LongDouble constant from a signed i64 with full precision.
    /// Uses direct integer-to-f128 conversion to preserve all 64 bits of precision.
    pub fn long_double_from_i64(val: i64) -> IrConst {
        let bytes = crate::common::long_double::i64_to_f128_bytes(val);
        IrConst::LongDouble(val as f64, bytes)
    }

    /// Create a LongDouble constant from an unsigned u64 with full precision.
    /// Uses direct integer-to-f128 conversion to preserve all 64 bits of precision.
    pub fn long_double_from_u64(val: u64) -> IrConst {
        let bytes = crate::common::long_double::u64_to_f128_bytes(val);
        IrConst::LongDouble(val as f64, bytes)
    }

    /// The long double an unsigned 128-bit integer converts to: rounded
    /// once, to nearest, at the precision the target's long double has.
    pub fn long_double_from_u128(val: u128) -> IrConst {
        let bytes = crate::common::long_double::u128_to_long_double_bytes(val);
        IrConst::LongDouble(val as f64, bytes)
    }

    /// [`IrConst::long_double_from_u128`] for a signed integer.
    pub fn long_double_from_i128(val: i128) -> IrConst {
        let bytes = crate::common::long_double::i128_to_long_double_bytes(val);
        IrConst::LongDouble(val as f64, bytes)
    }

    /// Get the raw f128 bytes from a LongDouble constant.
    pub fn long_double_bytes(&self) -> Option<&[u8; 16]> {
        match self {
            IrConst::LongDouble(_, bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Get the x87 80-bit byte representation for any float constant.
    /// For LongDouble, converts stored f128 bytes to x87 format (lossy: 112→64 bit mantissa).
    /// For F64/F32, converts to x87 format (widening, zero-fills lower mantissa bits).
    /// For integer types, converts to f64 first then to x87 bytes.
    pub fn x87_bytes(&self) -> [u8; 16] {
        match self {
            IrConst::LongDouble(_, f128_bytes) => {
                crate::common::long_double::f128_bytes_to_x87_bytes(f128_bytes)
            }
            _ => {
                if let Some(v) = self.to_f64() {
                    crate::common::long_double::f64_to_x87_bytes_simple(v)
                } else {
                    [0u8; 16]
                }
            }
        }
    }

    /// Returns true if this constant is the integer value one.
    ///
    /// Do not fold floating `x * 1.0` or `x / 1.0` through this predicate:
    /// without an explicit fast-math contract those rewrites can alter IEEE
    /// exception/rounding observability. Floating identities need their own
    /// opt-in legality gate instead of silently sharing integer algebra.
    pub fn is_one(&self) -> bool {
        matches!(
            self,
            IrConst::I8(1) | IrConst::I16(1) | IrConst::I32(1) | IrConst::I64(1) | IrConst::I128(1)
        )
    }

    /// Returns true if this constant is nonzero (for truthiness checks in const eval).
    pub fn is_nonzero(&self) -> bool {
        !self.is_zero()
    }

    /// Convert to a hashable key representation (using bit patterns for floats).
    pub fn to_hash_key(self) -> ConstHashKey {
        match self {
            IrConst::I8(v) => ConstHashKey::I8(v),
            IrConst::I16(v) => ConstHashKey::I16(v),
            IrConst::I32(v) => ConstHashKey::I32(v),
            IrConst::I64(v) => ConstHashKey::I64(v),
            IrConst::I128(v) => ConstHashKey::I128(v),
            IrConst::F32(v) => ConstHashKey::F32(v.to_bits()),
            IrConst::F64(v) => ConstHashKey::F64(v.to_bits()),
            IrConst::D32(v) => ConstHashKey::D32(v),
            IrConst::D64(v) => ConstHashKey::D64(v),
            IrConst::LongDouble(_, bytes) => ConstHashKey::LongDouble(bytes),
            IrConst::Zero => ConstHashKey::Zero,
        }
    }

    /// Extract as f64 (works for all numeric types).
    pub fn to_f64(self) -> Option<f64> {
        match self {
            IrConst::I8(v) => Some(v as f64),
            IrConst::I16(v) => Some(v as f64),
            IrConst::I32(v) => Some(v as f64),
            IrConst::I64(v) => Some(v as f64),
            IrConst::I128(v) => Some(v as f64),
            IrConst::F32(v) => Some(v as f64),
            IrConst::F64(v) => Some(v),
            IrConst::D32(_) | IrConst::D64(_) => None,
            IrConst::LongDouble(v, _) => Some(v),
            IrConst::Zero => Some(0.0),
        }
    }

    /// Cast a float value (as f64) to the target IR type, producing a new IrConst.
    /// For unsigned integer targets, converts via the unsigned type first to get correct
    /// wrapping behavior (e.g., 200.0 as u8 = 200, not saturated to i8 max).
    ///
    /// Integer targets use GCC `-fno-trapping-math` saturation: finite values
    /// outside the destination range become the destination min/max (so
    /// `(int)2147483648.0f` is INT_MAX, matching gcc.c-torture 20031003-1).
    /// NaN and infinities are not folded (they raise the invalid operation
    /// at runtime under IEEE 754 / `-ftrapping-math`).
    pub fn cast_float_to_target(fv: f64, target: IrType) -> Option<IrConst> {
        Some(match target {
            IrType::F64 => IrConst::F64(fv),
            IrType::F128 => IrConst::long_double(fv),
            IrType::F32 => IrConst::F32(fv as f32),
            IrType::I8
            | IrType::U8
            | IrType::I16
            | IrType::U16
            | IrType::I32
            | IrType::U32
            | IrType::I64
            | IrType::U64
            | IrType::Ptr
            | IrType::I128
            | IrType::U128 => return Self::saturate_float_to_int(fv, target),
            _ => return None,
        })
    }

    /// Saturating float-to-integer conversion for finite values.
    /// Returns None for NaN/Inf so callers can leave the cast unfolded.
    pub fn saturate_float_to_int(fv: f64, target: IrType) -> Option<IrConst> {
        if !fv.is_finite() {
            return None;
        }
        match target {
            IrType::I8 => {
                let sat = fv.clamp(i8::MIN as f64, i8::MAX as f64);
                Some(IrConst::I8(sat as i8))
            }
            IrType::U8 => {
                let sat = fv.clamp(0.0, u8::MAX as f64);
                Some(IrConst::I8(sat as u8 as i8))
            }
            IrType::I16 => {
                let sat = fv.clamp(i16::MIN as f64, i16::MAX as f64);
                Some(IrConst::I16(sat as i16))
            }
            IrType::U16 => {
                let sat = fv.clamp(0.0, u16::MAX as f64);
                Some(IrConst::I16(sat as u16 as i16))
            }
            IrType::I32 => {
                let sat = fv.clamp(i32::MIN as f64, i32::MAX as f64);
                Some(IrConst::I32(sat as i32))
            }
            IrType::U32 => {
                let sat = fv.clamp(0.0, u32::MAX as f64);
                Some(IrConst::I64(sat as u32 as i64))
            }
            IrType::I64 | IrType::Ptr => {
                // 2^63 is the first value that cannot be represented as i64.
                // i64::MAX is not exactly representable in f64, so compare
                // against 2^63 rather than `i64::MAX as f64`.
                if fv >= 9223372036854775808.0 {
                    Some(IrConst::from_i64(i64::MAX, target))
                } else if fv < -9223372036854775808.0 {
                    Some(IrConst::from_i64(i64::MIN, target))
                } else {
                    Some(IrConst::from_i64(fv as i64, target))
                }
            }
            IrType::U64 => {
                if fv >= 18446744073709551616.0 {
                    Some(IrConst::I64(-1))
                } else if fv <= 0.0 {
                    Some(IrConst::I64(0))
                } else {
                    Some(IrConst::I64(fv as u64 as i64))
                }
            }
            IrType::I128 => {
                // 2^127 ~ 1.7014118346046923e38
                if fv >= 170141183460469231731687303715884105728.0 {
                    Some(IrConst::I128(i128::MAX))
                } else if fv < -170141183460469231731687303715884105728.0 {
                    Some(IrConst::I128(i128::MIN))
                } else {
                    Some(IrConst::I128(fv as i128))
                }
            }
            IrType::U128 => {
                if fv >= 340282366920938463463374607431768211456.0 {
                    Some(IrConst::I128(-1))
                } else if fv <= 0.0 {
                    Some(IrConst::I128(0))
                } else {
                    Some(IrConst::I128(fv as u128 as i128))
                }
            }
            _ => None,
        }
    }

    /// Cast a long double (with f128 bytes) to the target IR type.
    /// Uses full precision for integer conversions.
    pub fn cast_long_double_to_target(bytes: &[u8; 16], target: IrType) -> Option<IrConst> {
        use crate::common::long_double::{
            f128_bytes_to_f32, f128_bytes_to_f64, f128_bytes_to_i64, f128_bytes_to_i128,
            f128_bytes_to_u64, f128_bytes_to_u128, long_double_value_bytes,
        };
        // Convert the value in the target long double format (x87: 64-bit
        // significand), rounding once: the f64 shadow would double-round to
        // float and truncate integers from a rounded value.
        let bytes = &long_double_value_bytes(bytes);
        Some(match target {
            IrType::F64 => IrConst::F64(f128_bytes_to_f64(bytes)),
            IrType::F128 => IrConst::long_double_with_bytes(f128_bytes_to_f64(bytes), *bytes),
            IrType::F32 => IrConst::F32(f128_bytes_to_f32(bytes)),
            // For integer targets, use full precision via f128 bytes
            IrType::I8 => IrConst::I8(f128_bytes_to_i64(bytes)? as i8),
            IrType::U8 => IrConst::I8(f128_bytes_to_u64(bytes)? as u8 as i8),
            IrType::I16 => IrConst::I16(f128_bytes_to_i64(bytes)? as i16),
            IrType::U16 => IrConst::I16(f128_bytes_to_u64(bytes)? as u16 as i16),
            IrType::I32 => IrConst::I32(f128_bytes_to_i64(bytes)? as i32),
            IrType::U32 => IrConst::I64(f128_bytes_to_u64(bytes)? as u32 as i64),
            IrType::I64 => IrConst::I64(f128_bytes_to_i64(bytes)?),
            IrType::Ptr => IrConst::ptr_int(f128_bytes_to_i64(bytes)?),
            IrType::U64 => IrConst::I64(f128_bytes_to_u64(bytes)? as i64),
            IrType::I128 => IrConst::I128(f128_bytes_to_i128(bytes)?),
            IrType::U128 => IrConst::I128(f128_bytes_to_u128(bytes)? as i128),
            _ => return None,
        })
    }

    /// Extract as i64 (integer constants only; floats return None).
    ///
    /// Exact: a 128-bit value outside the i64 range returns `None`, never its
    /// low half. A truncated constant read as a value is a miscompile (`(__int128)x
    /// == 2^64` folded to `x == 0`); callers that want the low 64 bits must say so
    /// with `to_i128()` and an explicit cast.
    pub fn to_i64(self) -> Option<i64> {
        match self {
            IrConst::I8(v) => Some(v as i64),
            IrConst::I16(v) => Some(v as i64),
            IrConst::I32(v) => Some(v as i64),
            IrConst::I64(v) => Some(v),
            IrConst::I128(v) => i64::try_from(v).ok(),
            IrConst::Zero => Some(0),
            IrConst::F32(_)
            | IrConst::F64(_)
            | IrConst::D32(_)
            | IrConst::D64(_)
            | IrConst::LongDouble(..) => None,
        }
    }

    /// Extract as i128 (integer constants only; floats return None).
    /// Unlike to_i64(), this preserves the full 128-bit value.
    pub fn to_i128(self) -> Option<i128> {
        match self {
            IrConst::I8(v) => Some(v as i128),
            IrConst::I16(v) => Some(v as i128),
            IrConst::I32(v) => Some(v as i128),
            IrConst::I64(v) => Some(v as i128),
            IrConst::I128(v) => Some(v),
            IrConst::Zero => Some(0),
            IrConst::F32(_)
            | IrConst::F64(_)
            | IrConst::D32(_)
            | IrConst::D64(_)
            | IrConst::LongDouble(..) => None,
        }
    }

    /// Extract as u64 (integer constants only; floats return None).
    pub fn to_u64(self) -> Option<u64> {
        match self {
            IrConst::I8(v) => Some(v as u64),
            IrConst::I16(v) => Some(v as u64),
            IrConst::I32(v) => Some(v as u64),
            IrConst::I64(v) => Some(v as u64),
            IrConst::I128(v) => Some(v as u64),
            IrConst::Zero => Some(0),
            IrConst::F32(_)
            | IrConst::F64(_)
            | IrConst::D32(_)
            | IrConst::D64(_)
            | IrConst::LongDouble(..) => None,
        }
    }

    /// Extract as usize (integer constants only).
    pub fn to_usize(self) -> Option<usize> {
        self.to_i64().map(|v| v as usize)
    }

    /// Extract as u32 (integer constants only).
    pub fn to_u32(self) -> Option<u32> {
        self.to_i64().map(|v| v as u32)
    }

    /// Convert to bytes in little-endian format, pushing onto a byte buffer.
    /// Writes `size` bytes for integer types, or full float representation for floats.
    /// For long double on ARM64, emits f64 approximation + zero padding (matching the
    /// ARM64 codegen's f64-based internal representation). For RISC-V, use
    /// `push_le_bytes_riscv` which emits full IEEE binary128.
    /// Use `push_le_bytes_x86` for x86 targets that need x87 80-bit extended precision.
    pub fn push_le_bytes(&self, out: &mut Vec<u8>, size: usize) {
        match self {
            IrConst::F32(v) => {
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            IrConst::F64(v) => {
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            IrConst::LongDouble(_, f128_bytes) => {
                // Default: emit full f128 bytes. For architecture-specific emission,
                // use push_le_bytes_x86 (x87 format) or push_le_bytes_riscv (f128 format).
                out.extend_from_slice(f128_bytes);
            }
            IrConst::I128(v) => {
                let le_bytes = v.to_le_bytes();
                out.extend_from_slice(&le_bytes[..size.min(16)]);
            }
            _ => {
                let le_bytes = self.to_i64().unwrap_or(0).to_le_bytes();
                if size <= 8 {
                    out.extend_from_slice(&le_bytes[..size]);
                } else {
                    // For sizes > 8 (e.g. __int128), zero-extend
                    out.extend_from_slice(&le_bytes);
                    out.extend_from_slice(&vec![0u8; size - 8]);
                }
            }
        }
    }

    /// Convert to bytes for x86-64 targets, using x87 80-bit extended precision
    /// for long doubles. This ensures correct memory representation when code
    /// type-puns long doubles through unions or integer arrays (e.g., TCC's CValue).
    pub fn push_le_bytes_x86(&self, out: &mut Vec<u8>, size: usize) {
        match self {
            IrConst::LongDouble(_, f128_bytes) => {
                // x86-64: convert f128 bytes to x87 80-bit format, emit 10 bytes + 6 padding.
                let x87 = crate::common::long_double::f128_bytes_to_x87_bytes(f128_bytes);
                out.extend_from_slice(&x87[..10]);
                out.extend_from_slice(&[0u8; 6]); // pad to 16 bytes
            }
            _ => self.push_le_bytes(out, size),
        }
    }

    /// Convert to bytes for RISC-V/ARM64 targets, using IEEE 754 binary128 format for
    /// long doubles. The f128 bytes are stored directly since they are already in
    /// IEEE binary128 format.
    pub fn push_le_bytes_riscv(&self, out: &mut Vec<u8>, size: usize) {
        match self {
            IrConst::LongDouble(_, f128_bytes) => {
                // ARM64/RISC-V: f128 bytes are already in IEEE binary128 format.
                out.extend_from_slice(f128_bytes);
            }
            _ => self.push_le_bytes(out, size),
        }
    }

    /// Create a pointer-width integer constant: I32 on ILP32 targets, I64 on LP64.
    /// Use this instead of hardcoding `IrConst::I64(val)` for pointer arithmetic
    /// step sizes, element sizes, and other constants in pointer-width operations.
    pub fn ptr_int(val: i64) -> Self {
        if crate::common::types::target_is_32bit() {
            IrConst::I32(val as i32)
        } else {
            IrConst::I64(val)
        }
    }

    /// Construct an IrConst of the given type from an i64 value.
    ///
    /// Store unsigned sub-64-bit types (U8, U16, U32) as I64 with zero-extended
    /// values to preserve unsigned semantics. Storing them in their native
    /// IrConst variants (I8, I16, I32) would cause to_i64() to sign-extend,
    /// turning e.g. U8(255) into -1 instead of 255.
    pub fn from_i64(val: i64, ty: IrType) -> Self {
        match ty {
            IrType::I8 => IrConst::I8(val as i8),
            // U8: store as I64 with zero-extended value to preserve unsigned semantics.
            // Using I8 would sign-extend when to_i64() is called (e.g.,
            // I8(0xFF as i8) = I8(-1) becomes -1 instead of 255).
            IrType::U8 => IrConst::I64(val as u8 as i64),
            IrType::I16 => IrConst::I16(val as i16),
            // U16: same as U8 - store as I64 with zero-extended value.
            IrType::U16 => IrConst::I64(val as u16 as i64),
            IrType::I32 => IrConst::I32(val as i32),
            // U32: store as I64 with zero-extended value to preserve unsigned semantics.
            // Using I32 would sign-extend when loaded as a 64-bit immediate (e.g.,
            // I32(-2147483648) becomes 0xFFFFFFFF80000000 instead of 0x0000000080000000).
            IrType::U32 => IrConst::I64(val as u32 as i64),
            // Ptr: use target-appropriate width (I32 on ILP32, I64 on LP64)
            IrType::Ptr => IrConst::ptr_int(val),
            // I128: sign-extend i64 to i128 (preserves signed value)
            IrType::I128 => IrConst::I128(val as i128),
            // U128: zero-extend by first reinterpreting i64 as u64, then widening to u128.
            // Using `val as i128` would sign-extend, turning e.g. the unsigned value
            // 0xCAFEBABE12345678 (stored as negative i64) into 0xFFFFFFFFFFFFFFFF_CAFEBABE12345678
            // instead of the correct 0x00000000_00000000_CAFEBABE12345678.
            IrType::U128 => IrConst::I128((val as u64 as u128) as i128),
            IrType::F32 => IrConst::F32(val as f32),
            IrType::F64 => IrConst::F64(val as f64),
            IrType::F128 => IrConst::long_double_from_i64(val),
            _ => IrConst::I64(val),
        }
    }

    /// The value `2^bits - 1` -- an all-ones mask over the low `bits` bits --
    /// represented in `ty`.
    ///
    /// A single width-correct constructor exists because getting this wrong is
    /// invisible in release builds and loud only in debug ones.  The mask MUST
    /// be accumulated in `u128`: `bits` reaches 127 for the 128-bit types, and
    /// an `i64` construction fails twice over --
    ///
    /// ```text
    ///   release (overflow-checks off):  1i64 << 64  ==  1i64     (shift masked
    ///                                   modulo 64), so a 2^64 mask came out 0
    ///                                   and `x % 2^64` compiled to `x & 0`;
    ///   debug   (overflow-checks on):   (1i64 << 63) - 1 panics -- "attempt to
    ///                                   subtract with overflow".
    /// ```
    ///
    /// `from_i64` cannot carry the result either: it sign-extends from 64 bits,
    /// so a mask with any bit set at or above bit 63 must be built as
    /// `IrConst::I128` directly.  Both of those bit the `x % 2^k` fold for
    /// 128-bit operands; see `simplify.rs`'s `SRem | URem` arm.
    ///
    /// `bits` is clamped to the type's width: a mask wider than the type is
    /// all-ones for that type, and clamping keeps the shift in range for every
    /// caller.
    pub fn low_mask(ty: IrType, bits: u32) -> Self {
        let width = ty.size().saturating_mul(8).min(128) as u32;
        let bits = bits.min(width);
        let mask: u128 = if bits >= 128 {
            u128::MAX
        } else {
            (1u128 << bits) - 1
        };
        match ty {
            // 128-bit: `from_i64` would sign-extend the low 64 bits, so the
            // mask is built at full width.  `mask as i128` is a bit-pattern
            // reinterpretation, which is what the IR constant stores -- for
            // `bits == 128` it yields all-ones, correct for both signednesses.
            IrType::I128 | IrType::U128 => IrConst::I128(mask as i128),
            // Every narrower type: the cast to i64 preserves the low 64 bits,
            // and `from_i64` narrows to the target width (so `I32` of 2^32-1
            // becomes the all-ones `I32(-1)`).  For a 64-bit type the i64 cast
            // is itself the bit pattern (`2^64-1` -> `-1` -> all-ones).
            _ => IrConst::from_i64(mask as i64, ty),
        }
    }

    /// Coerce this constant to match a target IrType, with optional source type for signedness.
    pub fn coerce_to_with_src(&self, target_ty: IrType, src_ty: Option<IrType>) -> IrConst {
        // Check if already the right type
        match (self, target_ty) {
            (IrConst::I8(_), IrType::I8 | IrType::U8) => return *self,
            (IrConst::I16(_), IrType::I16 | IrType::U16) => return *self,
            (IrConst::I32(_), IrType::I32) => return *self,
            // U32 is stored as I64 (zero-extended), so I32 must be converted
            (IrConst::I64(_), IrType::U32) => return *self,
            (IrConst::I64(_), IrType::I64 | IrType::U64) => return *self,
            // Ptr: on LP64 I64 is already correct; on ILP32 we need I32
            (IrConst::I64(v), IrType::Ptr) => {
                if crate::common::types::target_is_32bit() {
                    return IrConst::I32(*v as i32);
                }
                return *self;
            }
            (IrConst::I32(_), IrType::Ptr) => {
                if crate::common::types::target_is_32bit() {
                    return *self;
                }
                // On LP64, widen I32 to I64 for Ptr
            }
            (IrConst::I128(_), IrType::I128 | IrType::U128) => return *self,
            (IrConst::F32(_), IrType::F32) => return *self,
            (IrConst::F64(_), IrType::F64) => return *self,
            (IrConst::LongDouble(..), IrType::F64 | IrType::F128) => return *self,
            _ => {}
        }
        // A 128-bit integer (a 128-bit target returned above). The whole
        // integer converts, read by the source's signedness: through
        // `to_i64` a floating target saw the low half
        // (`double d = (unsigned __int128)1 << 127;` was 0.0).
        if let IrConst::I128(v) = *self {
            let unsigned = src_ty == Some(IrType::U128);
            return match target_ty {
                IrType::F32 if unsigned => IrConst::F32(v as u128 as f32),
                IrType::F32 => IrConst::F32(v as f32),
                IrType::F64 if unsigned => IrConst::F64(v as u128 as f64),
                IrType::F64 => IrConst::F64(v as f64),
                IrType::F128 if unsigned => IrConst::long_double_from_u128(v as u128),
                IrType::F128 => IrConst::long_double_from_i128(v),
                // A narrower integer: its low bits.
                _ => IrConst::from_i64(v as i64, target_ty),
            };
        }
        // Any other integer. Its value is the carrier, read at the width
        // of the source type where that type is unsigned (U32 0xFFFFFFF8 is
        // 4294967288, not -8) and as signed otherwise.
        if let Some(int_val) = self.to_i64() {
            let value: i128 = match src_ty.filter(|t| t.is_unsigned()) {
                Some(src) => match src.size() {
                    1 => i128::from(int_val as u8),
                    2 => i128::from(int_val as u16),
                    4 => i128::from(int_val as u32),
                    _ => i128::from(int_val as u64),
                },
                None => i128::from(int_val),
            };
            return match target_ty {
                // Widened by the SOURCE's signedness (C11 6.3.1.3): a
                // negative `int` fills an `unsigned __int128` with ones and
                // an `unsigned long` leaves the top of an `__int128` zero.
                // Widening by the target's instead made
                // `unsigned __int128 x = -1;` 2^64 - 1 and
                // `__int128 y = 0xffffffffffffffffULL;` -1 in every static
                // object.
                IrType::I128 | IrType::U128 => IrConst::I128(value),
                // One rounding, from the integer itself.
                IrType::F32 => IrConst::F32(value as f32),
                IrType::F64 => IrConst::F64(value as f64),
                IrType::F128 if value < 0 => IrConst::long_double_from_i64(value as i64),
                IrType::F128 => IrConst::long_double_from_u64(value as u64),
                _ => IrConst::from_i64(value as i64, target_ty),
            };
        }
        // A long double converts from its value in the target's format,
        // rounding once; its `double` shadow would round a second time on
        // the way to `float` and truncate integers from a rounded value.
        if let IrConst::LongDouble(_, bytes) = self {
            if let Some(result) = Self::cast_long_double_to_target(bytes, target_ty) {
                return result;
            }
        }
        // Convert float types: extract as f64 and use cast_float_to_target
        if let Some(fv) = self.to_f64() {
            if let Some(result) = Self::cast_float_to_target(fv, target_ty) {
                return result;
            }
        }
        *self
    }

    /// Coerce this constant to match a target IrType (assumes signed source for int-to-float).
    pub fn coerce_to(&self, target_ty: IrType) -> IrConst {
        self.coerce_to_with_src(target_ty, None)
    }

    /// Normalize a constant for _Bool storage: any nonzero value becomes I8(1), zero becomes I8(0).
    /// Implements C11 6.3.1.2: "When any scalar value is converted to _Bool, the result
    /// is 0 if the value compares equal to 0; otherwise, the result is 1."
    pub fn bool_normalize(&self) -> IrConst {
        IrConst::I8(if self.is_zero() { 0 } else { 1 })
    }

    /// Get the zero constant for a given IR type.
    pub fn zero(ty: IrType) -> IrConst {
        match ty {
            IrType::I8 | IrType::U8 => IrConst::I8(0),
            IrType::I16 | IrType::U16 => IrConst::I16(0),
            IrType::I32 => IrConst::I32(0),
            IrType::U32 => IrConst::I64(0),
            IrType::F32 => IrConst::F32(0.0),
            IrType::F64 => IrConst::F64(0.0),
            IrType::F128 => IrConst::long_double(0.0),
            _ => IrConst::I64(0),
        }
    }

    /// Narrow a constant to match a target IR type.
    /// If the constant is wider than needed (e.g., I64 for an I32 slot),
    /// truncate it to the correct width. This preserves the numeric value
    /// for values that fit, and truncates for values that don't.
    pub fn narrowed_to(self, ty: IrType) -> IrConst {
        match (&self, ty) {
            // Already the right type or narrower — return as-is
            (IrConst::I8(_), IrType::I8 | IrType::U8) => self,
            (IrConst::I16(_), IrType::I16 | IrType::U16) => self,
            (IrConst::I32(_), IrType::I32) => self,
            (IrConst::F32(_), IrType::F32) => self,
            (IrConst::F64(_), IrType::F64) => self,
            // Float cross conversion: F64 const into F32 slot and vice-versa.
            // This is not strictly \"narrowing\" but is required for exact
            // float merge slots (S25) where a constant of the other float
            // width reaches the store — e.g. `c ? 1.0 : f` with float `f`
            // would otherwise leave an F64 const in an F32 slot, which is
            // type-incorrect IR. The conversion is bit-exact per IEEE 754
            // (round-to-nearest, may overflow to inf, underflow to zero).
            (IrConst::F64(v), IrType::F32) => IrConst::F32(*v as f32),
            (IrConst::F32(v), IrType::F64) => IrConst::F64(*v as f64),
            // Wide integer constant being stored to a narrower slot
            (IrConst::I64(v), IrType::I8) => IrConst::I8(*v as i8),
            (IrConst::I64(v), IrType::U8) => IrConst::I64(*v as u8 as i64),
            (IrConst::I64(v), IrType::I16) => IrConst::I16(*v as i16),
            (IrConst::I64(v), IrType::U16) => IrConst::I64(*v as u16 as i64),
            (IrConst::I64(v), IrType::I32) => IrConst::I32(*v as i32),
            // U32 must use I64 with zero-extension to match from_i64() convention.
            // Using I32 would sign-extend when to_i64() is called (e.g.,
            // 0xFFFFFFFF stored as I32(-1) becomes -1 instead of 4294967295).
            (IrConst::I64(v), IrType::U32) => IrConst::I64(*v as u32 as i64),
            (IrConst::I32(v), IrType::I8) => IrConst::I8(*v as i8),
            (IrConst::I32(v), IrType::U8) => IrConst::I64(*v as u8 as i64),
            (IrConst::I32(v), IrType::I16) => IrConst::I16(*v as i16),
            (IrConst::I32(v), IrType::U16) => IrConst::I64(*v as u16 as i64),
            (IrConst::I32(v), IrType::U32) => IrConst::I64(*v as u32 as i64),
            // Pointer types on 32-bit: I64 -> I32
            (IrConst::I64(v), IrType::Ptr) => {
                if crate::common::types::target_is_32bit() {
                    IrConst::I32(*v as i32)
                } else {
                    self
                }
            }
            // Everything else: keep as-is (F64, I64, I128, etc.)
            _ => self,
        }
    }

    /// Serialize this constant to little-endian bytes.
    /// Returns a Vec containing the value in little-endian byte order.
    pub fn to_le_bytes(self) -> Vec<u8> {
        match self {
            IrConst::I8(v) => vec![v as u8],
            IrConst::I16(v) => v.to_le_bytes().to_vec(),
            IrConst::I32(v) => v.to_le_bytes().to_vec(),
            IrConst::I64(v) => v.to_le_bytes().to_vec(),
            IrConst::I128(v) => v.to_le_bytes().to_vec(),
            IrConst::F32(v) => v.to_bits().to_le_bytes().to_vec(),
            IrConst::F64(v) => v.to_bits().to_le_bytes().to_vec(),
            IrConst::D32(v) => v.to_le_bytes().to_vec(),
            IrConst::D64(v) => v.to_le_bytes().to_vec(),
            IrConst::LongDouble(_, bytes) => bytes.to_vec(),
            IrConst::Zero => vec![0],
        }
    }

    /// Get the one constant for a given IR type.
    pub fn one(ty: IrType) -> IrConst {
        match ty {
            IrType::I8 | IrType::U8 => IrConst::I8(1),
            IrType::I16 | IrType::U16 => IrConst::I16(1),
            IrType::I32 => IrConst::I32(1),
            IrType::U32 => IrConst::I64(1),
            IrType::F32 => IrConst::F32(1.0),
            IrType::F64 => IrConst::F64(1.0),
            IrType::F128 => IrConst::long_double(1.0),
            _ => IrConst::I64(1),
        }
    }
}

#[cfg(test)]
mod low_mask_tests {
    use super::*;

    /// Read a constant back as a 128-bit BIT PATTERN.  `to_i128` sign-extends
    /// the narrow variants, so masking to the type's width is what makes the
    /// all-ones cases comparable for signed and unsigned types alike.
    fn bits(c: IrConst, ty: IrType) -> u128 {
        let width = ty.size() * 8;
        let v = c.to_i128().expect("mask must be an integer constant") as u128;
        if width >= 128 {
            v
        } else {
            v & ((1u128 << width) - 1)
        }
    }

    /// The mask for `bits` in `ty` is exactly `2^bits - 1`, for every width
    /// and every bit position that a strength-reduced `x % 2^k` can ask for.
    ///
    /// This runs in the DEV profile, where `overflow-checks` are on.  A
    /// reintroduced `(1i64 << shift) - 1` panics here at shift 63 rather than
    /// silently miscompiling in a release build, which is the whole reason
    /// this constructor exists.
    #[test]
    fn low_mask_is_exact_at_every_width() {
        let types = [
            IrType::I8,
            IrType::U8,
            IrType::I16,
            IrType::U16,
            IrType::I32,
            IrType::U32,
            IrType::I64,
            IrType::U64,
            IrType::I128,
            IrType::U128,
        ];
        for ty in types {
            let width = ty.size() * 8;
            let max_bits = if width >= 128 { 128 } else { width };
            for k in 0..=max_bits {
                let want: u128 = if k >= 128 {
                    u128::MAX
                } else {
                    (1u128 << k) - 1
                };
                let got = bits(IrConst::low_mask(ty, k as u32), ty);
                // For a mask wider than the type the expectand saturates.
                let want_c = if k > width {
                    (1u128 << width) - 1
                } else {
                    want
                };
                assert_eq!(
                    got, want_c,
                    "low_mask({ty:?}, {k}) = {got:#x}, want {want_c:#x}"
                );
            }
        }
    }

    /// The two shifts that the old i64 construction got wrong, pinned
    /// individually so a regression names the exact case.
    #[test]
    fn low_mask_at_the_i64_boundary_is_not_wrapped_or_truncated() {
        // Release wrapped `1i64 << 64` to 1, so a 2^64 mask became 0.
        assert_eq!(
            bits(IrConst::low_mask(IrType::U128, 64), IrType::U128),
            u64::MAX as u128
        );
        assert_eq!(
            bits(IrConst::low_mask(IrType::I128, 64), IrType::I128),
            u64::MAX as u128
        );
        // `1i64 << 65` became 2, so the mask came out 1.
        assert_eq!(
            bits(IrConst::low_mask(IrType::U128, 65), IrType::U128),
            ((1u128 << 65) - 1)
        );
        // `(1i64 << 63) - 1` overflowed; the value was right only by wrapping.
        assert_eq!(
            bits(IrConst::low_mask(IrType::U128, 63), IrType::U128),
            ((1u128 << 63) - 1)
        );
        assert_eq!(
            bits(IrConst::low_mask(IrType::U64, 63), IrType::U64),
            ((1u128 << 63) - 1)
        );
        // The largest shift `const_power_of_two` can report for a 128-bit type.
        assert_eq!(
            bits(IrConst::low_mask(IrType::U128, 127), IrType::U128),
            ((1u128 << 127) - 1)
        );
    }

    /// `bits == width` must give all-ones for the type, including the 128-bit
    /// case where `mask as i128` reinterprets as -1.
    #[test]
    fn low_mask_saturates_to_all_ones() {
        for ty in [IrType::U8, IrType::U16, IrType::U32, IrType::U64] {
            let width = (ty.size() * 8) as u32;
            assert_eq!(
                bits(IrConst::low_mask(ty, width), ty),
                ((1u128 << width) - 1),
                "all-ones for {ty:?}"
            );
        }
        assert_eq!(
            bits(IrConst::low_mask(IrType::U128, 128), IrType::U128),
            u128::MAX
        );
        assert_eq!(
            bits(IrConst::low_mask(IrType::I128, 128), IrType::I128),
            u128::MAX
        );
        // A mask wider than the type clamps instead of shifting out of range.
        assert_eq!(
            bits(IrConst::low_mask(IrType::I32, 127), IrType::I32),
            u32::MAX as u128
        );
    }

    /// No width, and no over-wide `bits`, may panic -- in any profile.
    #[test]
    fn low_mask_never_panics() {
        for ty in [
            IrType::I8,
            IrType::U8,
            IrType::I32,
            IrType::U32,
            IrType::I64,
            IrType::U64,
            IrType::I128,
            IrType::U128,
            IrType::Ptr,
        ] {
            for k in [0u32, 1, 63, 64, 65, 127, 128, 129, u32::MAX] {
                let _ = IrConst::low_mask(ty, k);
            }
        }
    }

    /// The narrow types keep the exact bit pattern `from_i64` produced before
    /// this constructor existed, so the change is a no-op below 64 bits.
    #[test]
    fn low_mask_matches_from_i64_for_narrow_types() {
        for ty in [
            IrType::I8,
            IrType::U8,
            IrType::I16,
            IrType::U16,
            IrType::I32,
            IrType::U32,
        ] {
            let width = (ty.size() * 8) as u32;
            for k in 0..width {
                let mask = (1u128 << k) - 1;
                assert_eq!(
                    IrConst::low_mask(ty, k),
                    IrConst::from_i64(mask as i64, ty),
                    "low_mask({ty:?}, {k}) must equal the previous construction"
                );
            }
        }
    }
}

#[cfg(test)]
mod float_narrow_tests {
    use super::*;
    use crate::common::types::IrType;

    #[test]
    fn narrowed_to_f64_to_f32_basic() {
        let c = IrConst::F64(1.0);
        let narrowed = c.narrowed_to(IrType::F32);
        assert!(matches!(narrowed, IrConst::F32(v) if v == 1.0f32));
    }

    #[test]
    fn narrowed_to_f32_to_f64_basic() {
        let c = IrConst::F32(1.0f32);
        let narrowed = c.narrowed_to(IrType::F64);
        assert!(matches!(narrowed, IrConst::F64(v) if v == 1.0f64));
    }

    #[test]
    fn narrowed_to_float_rounding() {
        // Value that rounds: 1.0000001f64 -> F32
        let c = IrConst::F64(1.0000001);
        let narrowed = c.narrowed_to(IrType::F32);
        if let IrConst::F32(v) = narrowed {
            assert_eq!(v, 1.0000001f64 as f32);
        } else {
            panic!("expected F32");
        }
    }

    #[test]
    fn narrowed_to_float_overflow_inf() {
        // Large F64 that overflows F32 -> inf
        let c = IrConst::F64(1e40);
        let narrowed = c.narrowed_to(IrType::F32);
        if let IrConst::F32(v) = narrowed {
            assert!(v.is_infinite() && v.is_sign_positive());
        } else {
            panic!("expected F32 inf");
        }
    }

    #[test]
    fn narrowed_to_float_signed_zero() {
        let c_pos = IrConst::F64(0.0);
        let c_neg = IrConst::F64(-0.0);
        let n_pos = c_pos.narrowed_to(IrType::F32);
        let n_neg = c_neg.narrowed_to(IrType::F32);
        if let (IrConst::F32(vp), IrConst::F32(vn)) = (n_pos, n_neg) {
            assert!(vp == 0.0f32 && vp.is_sign_positive());
            assert!(vn == 0.0f32 && vn.is_sign_negative());
        } else {
            panic!("expected F32 zeros");
        }
    }

    #[test]
    fn narrowed_to_float_infinities() {
        let c_inf = IrConst::F64(f64::INFINITY);
        let c_ninf = IrConst::F64(f64::NEG_INFINITY);
        let n_inf = c_inf.narrowed_to(IrType::F32);
        let n_ninf = c_ninf.narrowed_to(IrType::F32);
        assert!(matches!(n_inf, IrConst::F32(v) if v.is_infinite() && v.is_sign_positive()));
        assert!(matches!(n_ninf, IrConst::F32(v) if v.is_infinite() && v.is_sign_negative()));
    }

    #[test]
    fn narrowed_to_float_subnormal() {
        // Smallest positive subnormal f64 -> should become 0 or subnormal f32
        let c = IrConst::F64(f64::MIN_POSITIVE / 2.0);
        let narrowed = c.narrowed_to(IrType::F32);
        // Just check it doesn't panic and returns F32
        assert!(matches!(narrowed, IrConst::F32(_)));
    }

    #[test]
    fn narrowed_to_float_nan_payload_same_width() {
        // Same-width NaN payload must be preserved bit-exact
        let bits: u32 = 0x7fc00001;
        let c = IrConst::F32(f32::from_bits(bits));
        let narrowed = c.narrowed_to(IrType::F32);
        if let IrConst::F32(v) = narrowed {
            assert_eq!(v.to_bits(), bits);
        } else {
            panic!("expected F32");
        }
        let bits64: u64 = 0x7ff8000000000001;
        let c64 = IrConst::F64(f64::from_bits(bits64));
        let narrowed64 = c64.narrowed_to(IrType::F64);
        if let IrConst::F64(v) = narrowed64 {
            assert_eq!(v.to_bits(), bits64);
        } else {
            panic!("expected F64");
        }
    }

    #[test]
    fn coerce_to_float_cross() {
        let c = IrConst::F64(2.5);
        let coerced = c.coerce_to(IrType::F32);
        assert!(matches!(coerced, IrConst::F32(v) if v == 2.5f32));
        let c2 = IrConst::F32(2.5f32);
        let coerced2 = c2.coerce_to(IrType::F64);
        assert!(matches!(coerced2, IrConst::F64(v) if v == 2.5f64));
    }

    #[test]
    fn coerce_to_int_to_float() {
        let c = IrConst::I64(0);
        let coerced = c.coerce_to(IrType::F64);
        assert!(matches!(coerced, IrConst::F64(v) if v == 0.0));
        let c2 = IrConst::I64(42);
        let coerced2 = c2.coerce_to(IrType::F32);
        assert!(matches!(coerced2, IrConst::F32(v) if v == 42.0f32));
    }
}

#[cfg(test)]
mod full_precision_truth_tests {
    use super::IrConst;

    #[test]
    fn long_double_truth_uses_payload_not_approximation() {
        // binary128 smallest subnormal, smallest normal, infinity and NaN.
        for bits in [
            1u128,
            1u128 << 112,
            0x7fffu128 << 112,
            (0x7fffu128 << 112) | 1,
        ] {
            for sign in [0, 1u128 << 127] {
                let c = IrConst::LongDouble(0.0, (bits | sign).to_le_bytes());
                assert!(!c.is_zero());
                assert!(c.is_nonzero());
            }
        }
        for bits in [0u128, 1u128 << 127] {
            let c = IrConst::LongDouble(1.0, bits.to_le_bytes());
            assert!(c.is_zero());
            assert!(!c.is_nonzero());
        }
    }
}

#[cfg(test)]
mod coerce_integer_tests {
    use super::IrConst;
    use crate::common::types::IrType;

    /// An integer widens to 128 bits by the signedness of its own type
    /// (C11 6.3.1.3), not the target's. By the target's, every static
    /// `unsigned __int128 x = -1;` was 2^64 - 1 and every
    /// `__int128 y = 0xffffffffffffffffULL;` was -1.
    #[test]
    fn widening_to_128_bits_follows_the_source() {
        let minus_one = IrConst::I32(-1);
        for target in [IrType::I128, IrType::U128] {
            assert_eq!(
                minus_one.coerce_to_with_src(target, Some(IrType::I32)),
                IrConst::I128(-1),
                "{target:?}"
            );
            assert_eq!(
                IrConst::I8(-128).coerce_to_with_src(target, Some(IrType::I8)),
                IrConst::I128(-128)
            );
            assert_eq!(
                IrConst::I64(-1).coerce_to_with_src(target, Some(IrType::U64)),
                IrConst::I128(i128::from(u64::MAX))
            );
            assert_eq!(
                IrConst::I64(i64::MIN).coerce_to_with_src(target, Some(IrType::U64)),
                IrConst::I128(1 << 63)
            );
            // A carrier that is the type's bits, not its value.
            assert_eq!(
                IrConst::I32(-8).coerce_to_with_src(target, Some(IrType::U32)),
                IrConst::I128(4294967288)
            );
            assert_eq!(
                IrConst::I8(-1).coerce_to_with_src(target, Some(IrType::U8)),
                IrConst::I128(255)
            );
            // No source type: a signed one.
            assert_eq!(minus_one.coerce_to(target), IrConst::I128(-1));
        }
    }

    /// A 128-bit integer converts whole. Through its low half,
    /// `double d = (unsigned __int128)1 << 127;` was 0.0.
    #[test]
    fn a_128_bit_integer_converts_to_a_floating_type_whole() {
        let top = IrConst::I128(i128::MIN);
        assert_eq!(
            top.coerce_to_with_src(IrType::F64, Some(IrType::U128)),
            IrConst::F64(170141183460469231731687303715884105728.0)
        );
        assert_eq!(
            top.coerce_to_with_src(IrType::F64, Some(IrType::I128)),
            IrConst::F64(-170141183460469231731687303715884105728.0)
        );
        assert_eq!(
            IrConst::I128(-(1 << 100)).coerce_to_with_src(IrType::F32, Some(IrType::I128)),
            IrConst::F32(-1267650600228229401496703205376.0)
        );
        assert_eq!(
            IrConst::I128(-1).coerce_to_with_src(IrType::F32, Some(IrType::U128)),
            IrConst::F32(f32::INFINITY)
        );
        assert_eq!(
            IrConst::I128((1 << 100) + 5).coerce_to_with_src(IrType::F128, Some(IrType::I128)),
            IrConst::long_double_from_i128(1 << 100)
        );
        // A narrower integer target takes the low bits.
        assert_eq!(
            IrConst::I128((1 << 100) + 5).coerce_to_with_src(IrType::I32, Some(IrType::I128)),
            IrConst::I32(5)
        );
    }

    /// One rounding from the integer to `float`.
    #[test]
    fn an_integer_rounds_once_into_a_float() {
        let above = (1i64 << 60) + (1 << 36) + 1;
        let expect = IrConst::F32(((1u64 << 60) + (1 << 37)) as f32);
        assert_eq!(
            IrConst::I64(above).coerce_to_with_src(IrType::F32, Some(IrType::I64)),
            expect
        );
        assert_eq!(
            IrConst::I64(above).coerce_to_with_src(IrType::F32, Some(IrType::U64)),
            expect
        );
        assert_eq!(
            IrConst::I64(-1).coerce_to_with_src(IrType::F64, Some(IrType::U64)),
            IrConst::F64(18446744073709551616.0)
        );
        assert_eq!(
            IrConst::I64(-1).coerce_to_with_src(IrType::F64, Some(IrType::I64)),
            IrConst::F64(-1.0)
        );
        assert_eq!(
            IrConst::I64(-1).coerce_to_with_src(IrType::F128, Some(IrType::U64)),
            IrConst::long_double_from_u64(u64::MAX)
        );
    }

    /// A long double narrows from its own value, once: 1 + 2^-24 + 2^-63
    /// is above the midpoint of two floats, and its `double` shadow is the
    /// midpoint.
    #[test]
    fn a_long_double_rounds_once_into_a_float() {
        let _target = crate::test_support::ScopedFlag::new(
            crate::common::types::target_long_double_is_f128,
            crate::common::types::set_target_long_double_is_f128,
            false,
        );
        let bytes =
            crate::common::long_double::parse_long_double_value_bytes("0x1.0000010000000002p0");
        let value = IrConst::long_double_with_bytes(
            crate::common::long_double::f128_bytes_to_f64(&bytes),
            bytes,
        );
        assert_eq!(
            value.coerce_to(IrType::F32),
            IrConst::F32(f32::from_bits(0x3f80_0001))
        );
        let whole = crate::common::long_double::parse_long_double_value_bytes("9007199254740993.0");
        let odd = IrConst::long_double_with_bytes(9007199254740992.0, whole);
        assert_eq!(odd.coerce_to(IrType::I64), IrConst::I64(9007199254740993));
    }
}

#[cfg(test)]
mod to_i64_exactness_tests {
    use super::*;

    #[test]
    fn a_128_bit_value_outside_i64_is_not_read_as_its_low_half() {
        // The low 64 bits of 2^64 are 0; reading them as the value folded
        // `(__int128)x == 2^64` to `x == 0`.
        assert_eq!(IrConst::I128(1i128 << 64).to_i64(), None);
        assert_eq!(IrConst::I128(-(1i128 << 63) - 1).to_i64(), None);
        assert_eq!(IrConst::I128((1i128 << 64) + 5).to_i64(), None);
    }

    #[test]
    fn a_128_bit_value_inside_i64_is_exact() {
        assert_eq!(IrConst::I128(-1).to_i64(), Some(-1));
        assert_eq!(IrConst::I128(i64::MIN as i128).to_i64(), Some(i64::MIN));
        assert_eq!(IrConst::I128(i64::MAX as i128).to_i64(), Some(i64::MAX));
    }

    #[test]
    fn narrow_integer_constants_are_unchanged() {
        assert_eq!(IrConst::I8(-3).to_i64(), Some(-3));
        assert_eq!(IrConst::I32(i32::MIN).to_i64(), Some(i64::from(i32::MIN)));
        assert_eq!(IrConst::Zero.to_i64(), Some(0));
    }
}
