//! Shared constant-expression arithmetic helpers.
//!
//! Used by both `sema::const_eval` and `ir::lowering::const_eval` for
//! compile-time constant expression evaluation with proper C semantics.
//!
//! The functions here handle the pure arithmetic: given IrConst operands and
//! width/signedness parameters, they compute the result. The callers (sema and
//! lowering) are responsible for determining width/signedness from their own
//! type systems (CType vs IrType) before calling these shared functions.

use crate::common::types::CType;
use crate::frontend::parser::ast::BinOp;
use crate::ir::reexports::IrConst;

// === Low-level arithmetic primitives ===

/// Wrap an i64 result to 32-bit width if `is_32bit` is true, otherwise return as-is.
/// This handles the C semantics of truncating arithmetic results to `int` width.
#[inline]
fn wrap_result(v: i64, is_32bit: bool) -> i64 {
    if is_32bit { v as i32 as i64 } else { v }
}

/// Perform an unsigned binary operation, handling 32-bit vs 64-bit width.
/// Converts operands to the appropriate unsigned type, applies the operation,
/// and sign-extends the result back to i64.
#[inline]
fn unsigned_op(l: i64, r: i64, is_32bit: bool, op: fn(u64, u64) -> u64) -> i64 {
    if is_32bit {
        op(l as u32 as u64, r as u32 as u64) as u32 as i64
    } else {
        op(l as u64, r as u64) as i64
    }
}

/// Convert a boolean to i64 (1 for true, 0 for false).
#[inline]
fn bool_to_i64(b: bool) -> i64 {
    if b { 1 } else { 0 }
}

// === Shared constant binary operation evaluators ===
//
// These replace the near-identical eval_const_binop / eval_const_binop_float
// implementations that were duplicated between sema::const_eval and
// ir::lowering::const_eval. Both callers now delegate here.

/// Evaluate a constant integer binary operation with proper C width/signedness.
///
/// The caller determines `is_32bit` and `is_unsigned` from their type system:
/// - sema uses CType: `(ctype_size <= 4, ctype.is_unsigned())`
/// - lowering uses IrType: `(ir_type.size() <= 4, ir_type.is_unsigned())`
///
/// Returns `Some(IrConst::I64(result))` or `None` for division by zero.
fn eval_const_binop_int(
    op: &BinOp,
    l: i64,
    r: i64,
    is_32bit: bool,
    is_unsigned: bool,
) -> Option<IrConst> {
    let result = match op {
        BinOp::Add => wrap_result(l.wrapping_add(r), is_32bit),
        BinOp::Sub => wrap_result(l.wrapping_sub(r), is_32bit),
        BinOp::Mul => wrap_result(l.wrapping_mul(r), is_32bit),
        BinOp::Div => {
            if r == 0 {
                return None;
            }
            if is_unsigned {
                unsigned_op(l, r, is_32bit, u64::wrapping_div)
            } else {
                wrap_result(l.wrapping_div(r), is_32bit)
            }
        }
        BinOp::Mod => {
            if r == 0 {
                return None;
            }
            if is_unsigned {
                unsigned_op(l, r, is_32bit, u64::wrapping_rem)
            } else {
                wrap_result(l.wrapping_rem(r), is_32bit)
            }
        }
        BinOp::BitAnd => l & r,
        BinOp::BitOr => l | r,
        BinOp::BitXor => l ^ r,
        BinOp::Shl => wrap_result(l.wrapping_shl(r as u32), is_32bit),
        BinOp::Shr => {
            if is_unsigned {
                unsigned_op(l, r, is_32bit, |a, b| a.wrapping_shr(b as u32))
            } else if is_32bit {
                (l as i32).wrapping_shr(r as u32) as i64
            } else {
                l.wrapping_shr(r as u32)
            }
        }
        BinOp::Eq => {
            if is_32bit {
                bool_to_i64(l as u32 == r as u32)
            } else if is_unsigned {
                bool_to_i64(l as u64 == r as u64)
            } else {
                bool_to_i64(l == r)
            }
        }
        BinOp::Ne => {
            if is_32bit {
                bool_to_i64(l as u32 != r as u32)
            } else if is_unsigned {
                bool_to_i64(l as u64 != r as u64)
            } else {
                bool_to_i64(l != r)
            }
        }
        BinOp::Lt => {
            if is_32bit {
                if is_unsigned {
                    bool_to_i64((l as u32) < (r as u32))
                } else {
                    bool_to_i64((l as i32) < (r as i32))
                }
            } else if is_unsigned {
                bool_to_i64((l as u64) < (r as u64))
            } else {
                bool_to_i64(l < r)
            }
        }
        BinOp::Gt => {
            if is_32bit {
                if is_unsigned {
                    bool_to_i64((l as u32) > (r as u32))
                } else {
                    bool_to_i64((l as i32) > (r as i32))
                }
            } else if is_unsigned {
                bool_to_i64((l as u64) > (r as u64))
            } else {
                bool_to_i64(l > r)
            }
        }
        BinOp::Le => {
            if is_32bit {
                if is_unsigned {
                    bool_to_i64((l as u32) <= (r as u32))
                } else {
                    bool_to_i64((l as i32) <= (r as i32))
                }
            } else if is_unsigned {
                bool_to_i64((l as u64) <= (r as u64))
            } else {
                bool_to_i64(l <= r)
            }
        }
        BinOp::Ge => {
            if is_32bit {
                if is_unsigned {
                    bool_to_i64((l as u32) >= (r as u32))
                } else {
                    bool_to_i64((l as i32) >= (r as i32))
                }
            } else if is_unsigned {
                bool_to_i64((l as u64) >= (r as u64))
            } else {
                bool_to_i64(l >= r)
            }
        }
        BinOp::LogicalAnd => bool_to_i64(l != 0 && r != 0),
        BinOp::LogicalOr => bool_to_i64(l != 0 || r != 0),
    };
    // Preserve the result width so that downstream operations (e.g., division
    // using the result of a shift) can correctly infer the C type. This is
    // critical for expressions like (1 << 31) / N where the shift result must
    // be recognized as 32-bit (INT_MIN = -2147483648) not 64-bit (positive).
    //
    // For unsigned 32-bit results, we must use I64 with zero-extension because
    // IrConst::I32 is signed and cannot correctly represent unsigned values >= 2^31.
    // E.g., (2147483647 * 2U + 1U) = 4294967295U would be stored as I32(-1),
    // which sign-extends to -1 (0xFFFFFFFFFFFFFFFF) when widened to 64-bit.
    // Using I64(4294967295) preserves the correct unsigned value.
    if is_32bit {
        if is_unsigned {
            Some(IrConst::I64(result as u32 as i64))
        } else {
            Some(IrConst::I32(result as i32))
        }
    } else {
        Some(IrConst::I64(result))
    }
}

/// An operand of a floating operation converted to `long double`
/// (C11 6.3.1.8), as the binary128 image long double constants are carried
/// in: a floating operand exactly; an integer by the signedness of its type,
/// rounded once at the precision the target's long double has (a 64-bit
/// integer is exact in every one).
fn long_double_operand(c: &IrConst, unsigned: bool) -> Option<[u8; 16]> {
    use crate::common::long_double as ld;
    Some(match c {
        IrConst::LongDouble(_, bytes) => *bytes,
        IrConst::F32(v) => ld::f64_to_f128_bytes_lossless(f64::from(*v)),
        IrConst::F64(v) => ld::f64_to_f128_bytes_lossless(*v),
        IrConst::I128(v) if unsigned => ld::u128_to_long_double_bytes(*v as u128),
        IrConst::I128(v) => ld::i128_to_long_double_bytes(*v),
        other => {
            let v = other.to_i64()?;
            if unsigned {
                ld::u64_to_f128_bytes(v as u64)
            } else {
                ld::i64_to_f128_bytes(v)
            }
        }
    })
}

/// An operand of a `float` or `double` operation converted to the
/// operation's type (C11 6.3.1.8), as a `double`: `single` says the common
/// type is `float`, to which an integer operand is rounded (once, from the
/// integer itself) before the operation sees it.
fn binary_float_operand(c: &IrConst, unsigned: bool, single: bool) -> Option<f64> {
    Some(match c {
        IrConst::F32(v) => f64::from(*v),
        IrConst::F64(v) => *v,
        IrConst::I128(v) => match (unsigned, single) {
            (true, true) => f64::from(*v as u128 as f32),
            (true, false) => *v as u128 as f64,
            (false, true) => f64::from(*v as f32),
            (false, false) => *v as f64,
        },
        other => {
            let v = other.to_i64()?;
            match (unsigned, single) {
                (true, true) => f64::from(v as u64 as f32),
                (true, false) => v as u64 as f64,
                (false, true) => f64::from(v as f32),
                (false, false) => v as f64,
            }
        }
    })
}

/// Evaluate a constant binary operation with a floating operand.
///
/// The operands are brought to the common type first (C11 6.3.1.8): `long
/// double` if either is one, else `double` if either is one, else `float`.
/// An integer operand converts by the signedness of its type
/// (`lhs_unsigned`, `rhs_unsigned`) and to that common type: read as signed
/// and as a `double` whatever the other operand was,
/// `0xffffffffffffffffULL * 1.0` folded to -1.0, `16777217 + 0.0f` kept the
/// bit a `float` does not have, and a `long` beside a `long double` lost
/// what a `double` cannot hold.
///
/// Long double arithmetic runs in the target's format: binary128 software
/// arithmetic where long double is binary128 (as `__addtf3` and the others
/// do at run time on AArch64 and RISC-V), x87 extended arithmetic on x86.
/// `float` arithmetic is computed in `double` and rounded: for `+ - * /`
/// of two `float`s that is the correctly rounded `float` result.
///
/// Comparison and logical operations always return `IrConst::I64`.
pub fn eval_const_binop_float(
    op: &BinOp,
    lhs: &IrConst,
    rhs: &IrConst,
    lhs_unsigned: bool,
    rhs_unsigned: bool,
) -> Option<IrConst> {
    use crate::common::long_double;

    let use_long_double =
        matches!(lhs, IrConst::LongDouble(..)) || matches!(rhs, IrConst::LongDouble(..));
    let use_f32 = !matches!(lhs, IrConst::F64(_)) && !matches!(rhs, IrConst::F64(_));

    // For long double arithmetic, use precision matching the target:
    // - ARM64/RISC-V: f128 software arithmetic (full 112-bit mantissa)
    // - x86/i686: x87 80-bit arithmetic (64-bit mantissa)
    if use_long_double {
        let la = long_double_operand(lhs, lhs_unsigned)?;
        let ra = long_double_operand(rhs, rhs_unsigned)?;
        if crate::common::types::target_long_double_is_f128() {
            // ARM64/RISC-V: full f128 software arithmetic

            match op {
                BinOp::Add => {
                    let result = long_double::f128_add(&la, &ra);
                    let approx = long_double::f128_bytes_to_f64(&result);
                    Some(IrConst::long_double_with_bytes(approx, result))
                }
                BinOp::Sub => {
                    let result = long_double::f128_sub(&la, &ra);
                    let approx = long_double::f128_bytes_to_f64(&result);
                    Some(IrConst::long_double_with_bytes(approx, result))
                }
                BinOp::Mul => {
                    let result = long_double::f128_mul(&la, &ra);
                    let approx = long_double::f128_bytes_to_f64(&result);
                    Some(IrConst::long_double_with_bytes(approx, result))
                }
                BinOp::Div => {
                    let result = long_double::f128_div(&la, &ra);
                    let approx = long_double::f128_bytes_to_f64(&result);
                    Some(IrConst::long_double_with_bytes(approx, result))
                }
                BinOp::Mod => {
                    let result = long_double::f128_rem(&la, &ra);
                    let approx = long_double::f128_bytes_to_f64(&result);
                    Some(IrConst::long_double_with_bytes(approx, result))
                }
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                    let cmp = long_double::f128_cmp(&la, &ra);
                    let result = match op {
                        BinOp::Eq => cmp == 0,
                        BinOp::Ne => cmp != 0,
                        BinOp::Lt => cmp == -1,
                        BinOp::Gt => cmp == 1,
                        BinOp::Le => cmp == -1 || cmp == 0,
                        BinOp::Ge => cmp == 1 || cmp == 0,
                        _ => unreachable!("inner match in const_arith has already-excluded op"),
                    };
                    Some(IrConst::I64(if result { 1 } else { 0 }))
                }
                BinOp::LogicalAnd | BinOp::LogicalOr => {
                    let zero = [0u8; 16];
                    let l_nonzero = long_double::f128_cmp(&la, &zero) != 0;
                    let r_nonzero = long_double::f128_cmp(&ra, &zero) != 0;
                    let result = match op {
                        BinOp::LogicalAnd => l_nonzero && r_nonzero,
                        BinOp::LogicalOr => l_nonzero || r_nonzero,
                        _ => unreachable!("inner match in const_arith has already-excluded op"),
                    };
                    Some(IrConst::I64(if result { 1 } else { 0 }))
                }
                _ => None,
            }
        } else {
            // x86/i686: x87 80-bit arithmetic
            let la = long_double::f128_bytes_to_x87_bytes(&la);
            let ra = long_double::f128_bytes_to_x87_bytes(&ra);

            match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    let result_x87 = match op {
                        BinOp::Add => long_double::x87_add(&la, &ra),
                        BinOp::Sub => long_double::x87_sub(&la, &ra),
                        BinOp::Mul => long_double::x87_mul(&la, &ra),
                        BinOp::Div => long_double::x87_div(&la, &ra),
                        BinOp::Mod => long_double::x87_rem(&la, &ra),
                        _ => unreachable!("inner match in const_arith has already-excluded op"),
                    };
                    let result_f128 = long_double::x87_bytes_to_f128_bytes(&result_x87);
                    let approx = long_double::x87_to_f64(&result_x87);
                    Some(IrConst::long_double_with_bytes(approx, result_f128))
                }
                // Compared in the format itself, as the arithmetic above is
                // done in it. Through `double`, two long doubles a `double`
                // cannot tell apart were equal (`1.0L + 0x1p-63L != 1.0L`
                // was 0) and one below the range of `double` was zero
                // (`1e-4950L && 1` was 0).
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                    // Unordered (a NaN) is `i32::MIN`: only `!=` holds.
                    let cmp = long_double::x87_cmp(&la, &ra);
                    let result = match op {
                        BinOp::Eq => cmp == 0,
                        BinOp::Ne => cmp != 0,
                        BinOp::Lt => cmp == -1,
                        BinOp::Gt => cmp == 1,
                        BinOp::Le => cmp == -1 || cmp == 0,
                        BinOp::Ge => cmp == 1 || cmp == 0,
                        _ => unreachable!("inner match in const_arith has already-excluded op"),
                    };
                    Some(IrConst::I64(if result { 1 } else { 0 }))
                }
                BinOp::LogicalAnd | BinOp::LogicalOr => {
                    // All-zero bytes are +0.0; a NaN compares unordered and
                    // is nonzero.
                    let zero = [0u8; 16];
                    let l_nonzero = long_double::x87_cmp(&la, &zero) != 0;
                    let r_nonzero = long_double::x87_cmp(&ra, &zero) != 0;
                    let result = match op {
                        BinOp::LogicalAnd => l_nonzero && r_nonzero,
                        BinOp::LogicalOr => l_nonzero || r_nonzero,
                        _ => unreachable!("inner match in const_arith has already-excluded op"),
                    };
                    Some(IrConst::I64(if result { 1 } else { 0 }))
                }
                _ => None,
            }
        }
    } else {
        // F32/F64 path: use native Rust arithmetic
        let l = binary_float_operand(lhs, lhs_unsigned, use_f32)?;
        let r = binary_float_operand(rhs, rhs_unsigned, use_f32)?;

        let make_float = |v: f64| -> IrConst {
            if use_f32 {
                IrConst::F32(v as f32)
            } else {
                IrConst::F64(v)
            }
        };

        match op {
            BinOp::Add => Some(make_float(l + r)),
            BinOp::Sub => Some(make_float(l - r)),
            BinOp::Mul => Some(make_float(l * r)),
            BinOp::Div => Some(make_float(l / r)),
            BinOp::Eq => Some(IrConst::I64(if l == r { 1 } else { 0 })),
            BinOp::Ne => Some(IrConst::I64(if l != r { 1 } else { 0 })),
            BinOp::Lt => Some(IrConst::I64(if l < r { 1 } else { 0 })),
            BinOp::Gt => Some(IrConst::I64(if l > r { 1 } else { 0 })),
            BinOp::Le => Some(IrConst::I64(if l <= r { 1 } else { 0 })),
            BinOp::Ge => Some(IrConst::I64(if l >= r { 1 } else { 0 })),
            BinOp::LogicalAnd => Some(IrConst::I64(if l != 0.0 && r != 0.0 { 1 } else { 0 })),
            BinOp::LogicalOr => Some(IrConst::I64(if l != 0.0 || r != 0.0 { 1 } else { 0 })),
            _ => None,
        }
    }
}

/// Evaluate a constant 128-bit integer binary operation.
///
/// Called when at least one operand is I128. Uses native Rust i128/u128 arithmetic
/// to avoid the truncation that occurs when using the i64 path.
///
/// `is_unsigned` is the signedness of the result type (for div/rem/shift/cmp).
/// `lhs_unsigned` and `rhs_unsigned` are the signedness of each operand's original
/// C type, used to correctly zero-extend or sign-extend when widening to i128.
/// Per C11 6.3.1.3, converting unsigned long long to __int128 preserves the value
/// (zero-extends), while converting signed long long sign-extends.
fn eval_const_binop_i128(
    op: &BinOp,
    lhs: &IrConst,
    rhs: &IrConst,
    is_unsigned: bool,
    lhs_unsigned: bool,
    rhs_unsigned: bool,
) -> Option<IrConst> {
    // When widening a non-I128 operand to 128-bit, use the operand's own signedness
    // to decide zero-extend vs sign-extend. This is critical for cases like:
    //   (i128)x << 64 | 0xFEDCBA9876543210ULL
    // where the RHS is unsigned long long (zero-extend) but the result type is
    // signed __int128.
    let l = if lhs_unsigned && !matches!(lhs, IrConst::I128(_)) {
        // Zero-extend: treat the i64 bit pattern as u64, then widen to u128
        (lhs.to_i64()? as u64 as u128) as i128
    } else {
        lhs.to_i128()?
    };
    let r = if rhs_unsigned && !matches!(rhs, IrConst::I128(_)) {
        (rhs.to_i64()? as u64 as u128) as i128
    } else {
        rhs.to_i128()?
    };

    let bool_result = |b: bool| -> Option<IrConst> { Some(IrConst::I64(if b { 1 } else { 0 })) };

    match op {
        BinOp::Add => Some(IrConst::I128(l.wrapping_add(r))),
        BinOp::Sub => Some(IrConst::I128(l.wrapping_sub(r))),
        BinOp::Mul => Some(IrConst::I128(l.wrapping_mul(r))),
        BinOp::Div => {
            if r == 0 {
                return None;
            }
            if is_unsigned {
                Some(IrConst::I128((l as u128).wrapping_div(r as u128) as i128))
            } else {
                Some(IrConst::I128(l.wrapping_div(r)))
            }
        }
        BinOp::Mod => {
            if r == 0 {
                return None;
            }
            if is_unsigned {
                Some(IrConst::I128((l as u128).wrapping_rem(r as u128) as i128))
            } else {
                Some(IrConst::I128(l.wrapping_rem(r)))
            }
        }
        BinOp::BitAnd => Some(IrConst::I128(l & r)),
        BinOp::BitOr => Some(IrConst::I128(l | r)),
        BinOp::BitXor => Some(IrConst::I128(l ^ r)),
        BinOp::Shl => Some(IrConst::I128(l.wrapping_shl(r as u32))),
        BinOp::Shr => {
            if is_unsigned {
                Some(IrConst::I128((l as u128).wrapping_shr(r as u32) as i128))
            } else {
                Some(IrConst::I128(l.wrapping_shr(r as u32)))
            }
        }
        BinOp::Eq => bool_result(l == r),
        BinOp::Ne => bool_result(l != r),
        BinOp::Lt => {
            if is_unsigned {
                bool_result((l as u128) < (r as u128))
            } else {
                bool_result(l < r)
            }
        }
        BinOp::Gt => {
            if is_unsigned {
                bool_result((l as u128) > (r as u128))
            } else {
                bool_result(l > r)
            }
        }
        BinOp::Le => {
            if is_unsigned {
                bool_result((l as u128) <= (r as u128))
            } else {
                bool_result(l <= r)
            }
        }
        BinOp::Ge => {
            if is_unsigned {
                bool_result((l as u128) >= (r as u128))
            } else {
                bool_result(l >= r)
            }
        }
        BinOp::LogicalAnd => bool_result(l != 0 && r != 0),
        BinOp::LogicalOr => bool_result(l != 0 || r != 0),
    }
}

/// Evaluate a constant binary operation, dispatching to int, i128, or float as needed.
///
/// This is the top-level entry point for constant binary evaluation.
/// The caller provides `is_32bit` and `is_unsigned` for the integer path.
/// `lhs_unsigned` and `rhs_unsigned` indicate the signedness of each operand's
/// original C type, used for correct widening to i128.
pub fn eval_const_binop(
    op: &BinOp,
    lhs: &IrConst,
    rhs: &IrConst,
    is_32bit: bool,
    is_unsigned: bool,
    lhs_unsigned: bool,
    rhs_unsigned: bool,
) -> Option<IrConst> {
    let lhs_is_float = matches!(
        lhs,
        IrConst::F32(_) | IrConst::F64(_) | IrConst::LongDouble(..)
    );
    let rhs_is_float = matches!(
        rhs,
        IrConst::F32(_) | IrConst::F64(_) | IrConst::LongDouble(..)
    );

    if lhs_is_float || rhs_is_float {
        return eval_const_binop_float(op, lhs, rhs, lhs_unsigned, rhs_unsigned);
    }

    // Use native i128 arithmetic when either operand is I128 to avoid truncation.
    if matches!(lhs, IrConst::I128(_)) || matches!(rhs, IrConst::I128(_)) {
        return eval_const_binop_i128(op, lhs, rhs, is_unsigned, lhs_unsigned, rhs_unsigned);
    }

    let l = lhs.to_i64()?;
    let r = rhs.to_i64()?;
    eval_const_binop_int(op, l, r, is_32bit, is_unsigned)
}

/// Negate a constant value (unary `-`).
/// Sub-int types are promoted to i32 per C integer promotion rules.
/// Uses wrapping negation to handle MIN values (e.g. -(-2^63) wraps to -2^63 in C).
pub fn negate_const(val: IrConst) -> Option<IrConst> {
    match val {
        IrConst::I128(v) => Some(IrConst::I128(v.wrapping_neg())),
        IrConst::I64(v) => Some(IrConst::I64(v.wrapping_neg())),
        IrConst::I32(v) => Some(IrConst::I32(v.wrapping_neg())),
        IrConst::I8(v) => Some(IrConst::I32((v as i32).wrapping_neg())),
        IrConst::I16(v) => Some(IrConst::I32((v as i32).wrapping_neg())),
        IrConst::F64(v) => Some(IrConst::F64(-v)),
        IrConst::F32(v) => Some(IrConst::F32(-v)),
        IrConst::LongDouble(v, f128_bytes) => {
            // Negate by flipping the sign bit in the f128 bytes directly,
            // preserving full 112-bit precision
            let val = u128::from_le_bytes(f128_bytes);
            let neg_val = val ^ (1u128 << 127);
            Some(IrConst::long_double_with_bytes(-v, neg_val.to_le_bytes()))
        }
        // C23 decimals: BID negation is an exact sign flip (top bit),
        // so `-0.5DF` folds bit-identically (including -0 preservation).
        // (D128 rides I128 and is handled by the caller's literal-shape
        // check: a blind integer negation would corrupt BID128/F128 bits.)
        IrConst::D32(v) => Some(IrConst::D32(crate::common::decimal::negate_bid32(v))),
        IrConst::D64(v) => Some(IrConst::D64(crate::common::decimal::negate_bid64(v))),
        _ => None,
    }
}

/// Convert a constant to a BID constant of decimal `width` (32/64/128).
/// The master compile-time decimal conversion, shared by static-init
/// lowering and decimal-target cast folding:
/// - integers convert by exact value (magnitudes that exceed the width's
///   precision round half-even; only infinity-bound magnitudes saturate);
/// - binary floats and binary128 convert through their EXACT decimal
///   expansion (GCC/mpfr bit-agreement; no shortest-repr double-rounding);
/// - BID sources decode and re-encode (cross-width-aware, half-even);
/// - NaN/Inf map to canonical BID specials (sign-preserving).
/// `src_ct` disambiguates the I128 carrier (integer vs `_Float128` vs
/// `_Decimal128`) and supplies integer signedness. Returns None for
/// non-scalar sources, kind-mismatched carriers, and unknown widths.
pub fn const_to_bid(val: &IrConst, src_ct: &CType, width: u8) -> Option<IrConst> {
    use crate::common::decimal::*;
    let enc = |neg: bool, digits: &[u8], exp: i32| -> Option<IrConst> {
        // Funnel-normalize to `round_to_prec`'s entry contract (normalized
        // or empty): producers spell zero differently (`&[0]` for
        // `IrConst::Zero`/binary zero, `"0"` from decoded BID coefficients),
        // and one canonicalization here beats trusting every producer.
        let digits: &[u8] = match digits.iter().position(|&d| d != 0) {
            Some(p) => &digits[p..],
            None => &[],
        };
        match width {
            32 => Some(IrConst::D32(encode_bid32(neg, digits, exp))),
            64 => Some(IrConst::D64(encode_bid64(neg, digits, exp))),
            128 => {
                let (hi, lo) = encode_bid128(neg, digits, exp);
                Some(IrConst::I128((((hi as u128) << 64) | lo as u128) as i128))
            }
            _ => None,
        }
    };
    let enc_special = |neg: bool, is_nan: bool| -> Option<IrConst> {
        // GCC canonicalizes float-source NaN to +NaN (0.0/0.0 and even
        // -nan("") both yield 0x7C000000); infinities keep their sign.
        let neg = neg && !is_nan;
        let s32 = (neg as u32) << 31;
        let s64 = (neg as u64) << 63;
        match width {
            32 => Some(IrConst::D32(
                (if is_nan { BID32_NAN } else { BID32_INF }) | s32,
            )),
            64 => Some(IrConst::D64(
                (if is_nan { BID64_NAN } else { BID64_INF }) | s64,
            )),
            128 => {
                let hi = (if is_nan { BID128_NAN_HI } else { BID128_INF_HI }) | s64;
                Some(IrConst::I128(((hi as u128) << 64) as i128))
            }
            _ => None,
        }
    };
    let enc_binary = |bf: BinaryFloat| -> Option<IrConst> {
        match bf {
            // Binary-source zero carries exponent -1 (GCC: 0.0 -> coef 0,
            // e=-1 at all widths; literal/int zeros keep their own exp).
            BinaryFloat::Zero(neg) => enc(neg, &[0], -1),
            BinaryFloat::Inf(neg) => enc_special(neg, false),
            BinaryFloat::Nan(neg) => enc_special(neg, true),
            BinaryFloat::Finite(neg, mant, exp2) => {
                let (digits, exp10) = binary_to_decimal_digits(mant, exp2);
                enc(neg, &digits, exp10)
            }
        }
    };
    // Integer sources: magnitude + sign (unsigned ctypes reinterpret bits).
    let int_src = |mag: u128, neg: bool| -> Option<IrConst> {
        match width {
            32 => Some(IrConst::D32(encode_int_bid32(mag, neg))),
            64 => Some(IrConst::D64(encode_int_bid64(mag, neg))),
            128 => {
                let (hi, lo) = encode_int_bid128(mag, neg);
                Some(IrConst::I128((((hi as u128) << 64) | lo as u128) as i128))
            }
            _ => None,
        }
    };
    match val {
        IrConst::Zero => enc(false, &[0], 0),
        IrConst::I8(v) => {
            if src_ct.is_unsigned() {
                int_src(*v as u8 as u128, false)
            } else {
                int_src(v.unsigned_abs() as u128, *v < 0)
            }
        }
        IrConst::I16(v) => match src_ct {
            CType::Float16 => enc_binary(decode_f32_bits(
                super::half_float::f16_bits_to_f32(*v as u16).to_bits(),
            )),
            CType::BFloat16 => enc_binary(decode_f32_bits(
                super::half_float::bf16_bits_to_f32(*v as u16).to_bits(),
            )),
            _ if src_ct.is_unsigned() => int_src(*v as u16 as u128, false),
            _ => int_src(v.unsigned_abs() as u128, *v < 0),
        },
        IrConst::I32(v) => {
            if src_ct.is_unsigned() {
                int_src(*v as u32 as u128, false)
            } else {
                int_src(v.unsigned_abs() as u128, *v < 0)
            }
        }
        IrConst::I64(v) => {
            if src_ct.is_unsigned() {
                int_src(*v as u64 as u128, false)
            } else {
                int_src(v.unsigned_abs() as u128, *v < 0)
            }
        }
        IrConst::I128(v) => match src_ct {
            CType::Int128 => int_src(v.unsigned_abs(), *v < 0),
            CType::UInt128 => int_src(*v as u128, false),
            CType::Float128 => enc_binary(decode_f128_bits(*v as u128)),
            CType::Decimal128 => {
                if width == 128 {
                    return Some(*val);
                }
                let b = *v as u128;
                let (hi, lo) = ((b >> 64) as u64, b as u64);
                match decode_bid128(hi, lo) {
                    Some((neg, c, e)) => {
                        let s = c.to_string();
                        let digits: Vec<u8> = s.bytes().map(|ch| ch - b'0').collect();
                        enc(neg, &digits, e)
                    }
                    None => {
                        let (neg, is_nan) = bid128_special_hi(hi);
                        enc_special(neg, is_nan)
                    }
                }
            }
            _ => None,
        },
        IrConst::F32(v) => enc_binary(decode_f32_bits(v.to_bits())),
        IrConst::F64(v) => enc_binary(decode_f64_bits(v.to_bits())),
        IrConst::LongDouble(_, bytes) => {
            // LongDouble constants pair an f64 approximation with exact
            // binary128 bytes: convert from the bytes, never the approx.
            enc_binary(decode_f128_bits(u128::from_le_bytes(*bytes)))
        }
        // Same-width BID sources pass through bit-identically (preserving
        // any non-canonical quantum); cross-width sources decode and
        // re-encode with half-even rounding.
        IrConst::D32(v) => {
            if width == 32 {
                return Some(*val);
            }
            match decode_bid32(*v) {
                Some((neg, c, e)) => {
                    let s = c.to_string();
                    let digits: Vec<u8> = s.bytes().map(|ch| ch - b'0').collect();
                    enc(neg, &digits, e)
                }
                None => {
                    let (neg, is_nan) = bid32_special(*v);
                    enc_special(neg, is_nan)
                }
            }
        }
        IrConst::D64(v) => {
            if width == 64 {
                return Some(*val);
            }
            match decode_bid64(*v) {
                Some((neg, c, e)) => {
                    let s = c.to_string();
                    let digits: Vec<u8> = s.bytes().map(|ch| ch - b'0').collect();
                    enc(neg, &digits, e)
                }
                None => {
                    let (neg, is_nan) = bid64_special(*v);
                    enc_special(neg, is_nan)
                }
            }
        }
    }
}

/// Bitwise NOT of a constant value (unary `~`).
/// Sub-int types are promoted to i32 per C integer promotion rules.
pub fn bitnot_const(val: IrConst) -> Option<IrConst> {
    match val {
        IrConst::I128(v) => Some(IrConst::I128(!v)),
        IrConst::I64(v) => Some(IrConst::I64(!v)),
        IrConst::I32(v) => Some(IrConst::I32(!v)),
        IrConst::I8(v) => Some(IrConst::I32(!(v as i32))),
        IrConst::I16(v) => Some(IrConst::I32(!(v as i32))),
        _ => None,
    }
}

/// Check if an AST expression is a zero literal (0 or cast of 0).
/// Used for offsetof pattern detection: `&((type*)0)->member`.
pub fn is_zero_expr(expr: &crate::frontend::parser::ast::Expr) -> bool {
    use crate::frontend::parser::ast::Expr;
    match expr {
        Expr::IntLiteral(0, _)
        | Expr::UIntLiteral(0, _)
        | Expr::LongLiteral(0, _)
        | Expr::ULongLiteral(0, _)
        | Expr::LongLongLiteral(0, _)
        | Expr::ULongLongLiteral(0, _) => true,
        Expr::Cast(_, inner, _, _) => is_zero_expr(inner),
        _ => false,
    }
}

/// Check if an AST expression is a null pointer constant per C11 6.3.2.3p3:
/// "An integer constant expression with the value 0, or such an expression
///  cast to type void *, is called a null pointer constant."
///
/// This is stricter than is_zero_expr because it requires the expression to be
/// an integer constant expression (ICE), not just evaluating to zero at runtime.
/// For example, `(void*)((long)(volatile_var) * 0l)` is NOT an NPC because
/// `(long)(volatile_var) * 0l` is not an ICE (it involves a volatile variable).
pub fn is_null_pointer_constant(expr: &crate::frontend::parser::ast::Expr) -> bool {
    use crate::frontend::parser::ast::Expr;
    use crate::frontend::parser::ast::TypeSpecifier;
    match expr {
        // Integer literal 0 is an NPC
        Expr::IntLiteral(0, _)
        | Expr::UIntLiteral(0, _)
        | Expr::LongLiteral(0, _)
        | Expr::ULongLiteral(0, _)
        | Expr::LongLongLiteral(0, _)
        | Expr::ULongLongLiteral(0, _) => true,
        // (void*)ICE_zero is an NPC
        Expr::Cast(ts, inner, _, _) => {
            if let TypeSpecifier::Pointer(p, _) = ts {
                if matches!(p.as_ref(), TypeSpecifier::Void) {
                    // Cast to void*: the shared void-pointer predicate decides
                    // (it also excludes `(const void *)0`), so no recursion.
                    return is_void_pointer_null_constant(
                        expr,
                        &|t| {
                            matches!(t, TypeSpecifier::Pointer(p, _)
                                if matches!(p.as_ref(), TypeSpecifier::Void))
                        },
                        &is_integer_constant_expr_zero,
                    );
                }
            }
            // Cast to non-void-pointer type: still check if it's an NPC
            // (e.g. (int)0 is still an ICE zero)
            is_null_pointer_constant(inner)
        }
        _ => false,
    }
}

/// The void-pointer form of a null pointer constant (C23 6.3.2.3p3): an integer
/// constant expression with value 0 cast to an UNQUALIFIED `void *`. This is the
/// one predicate both semantic analysis and lowering use for that form; the two
/// callers differ only in how they decide that a cast's type is `void *` and
/// that its operand is an integer constant zero: sema resolves typedef names
/// (`typedef void *NPT; (NPT)0`) and folds the operand with its evaluator, while
/// the syntactic caller checks the `TypeSpecifier` shape with the AST test. The
/// `pointee_qualified` flag of the cast excludes `(const void *)0`.
pub fn is_void_pointer_null_constant(
    expr: &crate::frontend::parser::ast::Expr,
    is_void_pointer: &dyn Fn(&crate::frontend::parser::ast::TypeSpecifier) -> bool,
    is_zero: &dyn Fn(&crate::frontend::parser::ast::Expr) -> bool,
) -> bool {
    use crate::frontend::parser::ast::Expr;
    let Expr::Cast(ts, inner, _, qualifiers) = expr else {
        return false;
    };
    !qualifiers.pointee_qualified && is_void_pointer(ts) && is_zero(inner)
}

/// Check if an expression is an integer constant expression that evaluates to 0.
/// An ICE can only contain literals, sizeof, alignof, enum constants, and operations
/// on these. It cannot contain variable references, function calls, or volatile accesses.
fn is_integer_constant_expr_zero(expr: &crate::frontend::parser::ast::Expr) -> bool {
    // First check if the expression is purely constant (no variable refs)
    if !is_syntactically_constant(expr) {
        return false;
    }
    // Then check if it evaluates to zero
    is_zero_valued_constant(expr)
}

/// Check if an expression is syntactically constant (contains no variable references,
/// function calls, or other non-constant elements). This is a conservative check for
/// integer constant expressions per C11 6.6.
fn is_syntactically_constant(expr: &crate::frontend::parser::ast::Expr) -> bool {
    use crate::frontend::parser::ast::Expr;
    match expr {
        // Literals are constant
        Expr::IntLiteral(_, _)
        | Expr::UIntLiteral(_, _)
        | Expr::LongLiteral(_, _)
        | Expr::ULongLiteral(_, _)
        | Expr::LongLongLiteral(_, _)
        | Expr::ULongLongLiteral(_, _)
        | Expr::CharLiteral(_, _)
        | Expr::FloatLiteral(_, _)
        | Expr::FloatLiteralF32(_, _)
        | Expr::FloatLiteralLongDouble(_, _, _) => true,

        // sizeof and alignof are constant (even when applied to expressions)
        Expr::Sizeof(_, _)
        | Expr::Alignof(_, _)
        | Expr::AlignofExpr(_, _)
        | Expr::GnuAlignof(_, _)
        | Expr::GnuAlignofExpr(_, _) => true,

        // Casts of constant expressions are constant
        Expr::Cast(_, inner, _, _) => is_syntactically_constant(inner),

        // Unary ops on constant expressions are constant
        Expr::UnaryOp(_, inner, _) | Expr::PostfixOp(_, inner, _) => {
            is_syntactically_constant(inner)
        }

        // Binary ops on constant expressions are constant
        Expr::BinaryOp(_, lhs, rhs, _) => {
            is_syntactically_constant(lhs) && is_syntactically_constant(rhs)
        }

        // Conditional on constant expressions is constant
        Expr::Conditional(cond, then_e, else_e, _) => {
            is_syntactically_constant(cond)
                && is_syntactically_constant(then_e)
                && is_syntactically_constant(else_e)
        }

        // Variable references, function calls, etc. are NOT constant
        // This includes identifiers that might be enum constants, but
        // for the NPC check we're conservative and treat them as non-constant.
        // This is fine because enum-constant-based NPCs would be caught by
        // the literal zero check above.
        _ => false,
    }
}

/// Check if a syntactically-constant expression evaluates to zero.
/// Only call this after is_syntactically_constant returns true.
fn is_zero_valued_constant(expr: &crate::frontend::parser::ast::Expr) -> bool {
    use crate::frontend::parser::ast::Expr;
    match expr {
        Expr::IntLiteral(v, _) => *v == 0,
        Expr::UIntLiteral(v, _) => *v == 0,
        Expr::LongLiteral(v, _) => *v == 0,
        Expr::ULongLiteral(v, _) => *v == 0,
        Expr::LongLongLiteral(v, _) => *v == 0,
        Expr::ULongLongLiteral(v, _) => *v == 0,
        Expr::CharLiteral(v, _) => *v == '\0',
        // Cast of zero is zero
        Expr::Cast(_, inner, _, _) => is_zero_valued_constant(inner),
        // x * 0 = 0 for any constant x; 0 * x = 0
        Expr::BinaryOp(BinOp::Mul, lhs, rhs, _) => {
            is_zero_valued_constant(lhs) || is_zero_valued_constant(rhs)
        }
        // 0 + 0, 0 - 0, 0 & x, etc. - be conservative, only handle * 0
        // For other ops, we'd need full evaluation which is complex.
        // The * 0 case is the critical one for __is_constexpr.
        _ => false,
    }
}

/// Evaluate raw u64 bit truncation and sign extension for a cast chain.
///
/// Given raw bits from a source value, truncates to `target_width` bits
/// and optionally sign-extends back to 64 bits. Returns `(result_bits, target_signed)`.
///
/// The caller determines `target_width` and `target_signed` from their type system.
pub fn truncate_and_extend_bits(
    bits: u64,
    target_width: usize,
    target_signed: bool,
) -> (u64, bool) {
    // Truncate to target width
    let truncated = if target_width >= 64 || target_width == 0 {
        bits
    } else {
        bits & ((1u64 << target_width) - 1)
    };

    // If target is signed, sign-extend to 64 bits
    let result = if target_signed && target_width < 64 && target_width > 0 {
        let sign_bit = 1u64 << (target_width - 1);
        if truncated & sign_bit != 0 {
            truncated | !((1u64 << target_width) - 1)
        } else {
            truncated
        }
    } else {
        truncated
    };

    (result, target_signed)
}

#[cfg(test)]
mod floating_operand_tests {
    use super::{eval_const_binop, eval_const_binop_float};
    use crate::common::long_double as ld;
    use crate::frontend::parser::ast::BinOp;
    use crate::ir::reexports::IrConst;

    /// The x87 format for the length of a test (the folds of a long double
    /// run in the target's format).
    fn x87() -> crate::test_support::ScopedFlag {
        use crate::common::types::{set_target_long_double_is_f128, target_long_double_is_f128};
        crate::test_support::ScopedFlag::new(
            target_long_double_is_f128,
            set_target_long_double_is_f128,
            false,
        )
    }

    fn fold(op: BinOp, l: IrConst, r: IrConst, l_unsigned: bool, r_unsigned: bool) -> IrConst {
        eval_const_binop_float(&op, &l, &r, l_unsigned, r_unsigned).expect("folds")
    }

    fn long_double(text: &str) -> IrConst {
        let bytes = ld::parse_long_double_value_bytes(text);
        IrConst::long_double_with_bytes(ld::f128_bytes_to_f64(&bytes), bytes)
    }

    fn truth(c: IrConst) -> bool {
        c.to_i64().expect("an integer result") != 0
    }

    /// An integer beside a `double` converts by the signedness of its type.
    /// Read as signed, `0xffffffffffffffffULL * 1.0` was -1.0.
    #[test]
    fn an_unsigned_integer_operand_is_not_read_as_signed() {
        let all_ones = IrConst::I64(-1);
        assert_eq!(
            fold(BinOp::Mul, all_ones, IrConst::F64(1.0), true, false),
            IrConst::F64(18446744073709551616.0)
        );
        assert_eq!(
            fold(BinOp::Mul, all_ones, IrConst::F64(1.0), false, false),
            IrConst::F64(-1.0)
        );
        assert_eq!(
            fold(
                BinOp::Add,
                IrConst::F64(0.0),
                IrConst::I64(i64::MIN),
                false,
                true
            ),
            IrConst::F64(9223372036854775808.0)
        );
        assert!(truth(fold(
            BinOp::Gt,
            all_ones,
            IrConst::F32(0.0),
            true,
            false
        )));
        // 128-bit operands too.
        assert_eq!(
            fold(
                BinOp::Add,
                IrConst::I128(-1),
                IrConst::F64(0.0),
                true,
                false
            ),
            IrConst::F64(340282366920938463463374607431768211456.0)
        );
        assert_eq!(
            fold(
                BinOp::Add,
                IrConst::I128(-1),
                IrConst::F64(0.0),
                false,
                false
            ),
            IrConst::F64(-1.0)
        );
    }

    /// Beside a `float` the common type is `float`: the integer converts to
    /// it, and the result is a `float`. In `double`, `16777217 + 0.0f` kept
    /// the bit a `float` does not have and `1 / 3.0f` was not `1.0f / 3.0f`.
    #[test]
    fn an_integer_beside_a_float_converts_to_float() {
        assert_eq!(
            fold(
                BinOp::Add,
                IrConst::I32(16777217),
                IrConst::F32(0.0),
                false,
                false
            ),
            IrConst::F32(16777216.0)
        );
        assert_eq!(
            fold(BinOp::Div, IrConst::I32(1), IrConst::F32(3.0), false, false),
            IrConst::F32(1.0 / 3.0)
        );
        assert_eq!(
            fold(BinOp::Mul, IrConst::F32(0.1), IrConst::I32(3), false, false),
            IrConst::F32(0.1 * 3.0)
        );
        // One rounding from the integer: 2^60 + 2^36 + 1 is above the
        // midpoint of two floats.
        let above = (1i64 << 60) + (1 << 36) + 1;
        assert_eq!(
            fold(
                BinOp::Add,
                IrConst::I64(above),
                IrConst::F32(0.0),
                false,
                false
            ),
            IrConst::F32(((1u64 << 60) + (1 << 37)) as f32)
        );
        assert!(truth(fold(
            BinOp::Eq,
            IrConst::I32(16777217),
            IrConst::F32(16777216.0),
            false,
            false
        )));
        // Beside a `double` it is a `double`, and exact here.
        assert_eq!(
            fold(
                BinOp::Add,
                IrConst::I32(16777217),
                IrConst::F64(0.0),
                false,
                false
            ),
            IrConst::F64(16777217.0)
        );
        assert_eq!(
            fold(
                BinOp::Add,
                IrConst::F32(16777216.0),
                IrConst::F64(1.0),
                false,
                false
            ),
            IrConst::F64(16777217.0)
        );
    }

    /// Long doubles compare in their own format. Through `double`, two that
    /// a `double` cannot tell apart were equal and one below its range was
    /// zero.
    #[test]
    fn long_doubles_compare_at_their_own_precision() {
        let _target = x87();
        let max = long_double("18446744073709551615.0");
        let below = long_double("18446744073709551614.0");
        assert!(truth(fold(BinOp::Gt, max, below, false, false)));
        assert!(truth(fold(BinOp::Ne, max, below, false, false)));
        assert!(!truth(fold(BinOp::Eq, max, below, false, false)));
        assert!(truth(fold(BinOp::Le, below, max, false, false)));
        let one = long_double("1.0");
        let sum = fold(BinOp::Add, one, long_double("0x1p-63"), false, false);
        assert!(truth(fold(BinOp::Ne, sum, one, false, false)));
        assert!(truth(fold(BinOp::Gt, sum, one, false, false)));
        // Below the range of `double`, and not zero.
        let tiny = long_double("1e-4950");
        assert!(truth(fold(BinOp::Gt, tiny, IrConst::I32(0), false, false)));
        assert!(truth(fold(
            BinOp::LogicalAnd,
            tiny,
            IrConst::I32(1),
            false,
            false
        )));
        assert!(truth(fold(
            BinOp::LogicalOr,
            tiny,
            IrConst::I32(0),
            false,
            false
        )));
        assert!(!truth(fold(
            BinOp::LogicalAnd,
            long_double("0.0"),
            tiny,
            false,
            false
        )));
        assert!(!truth(fold(
            BinOp::LogicalOr,
            long_double("-0.0"),
            IrConst::I32(0),
            false,
            false
        )));
        // A NaN: only `!=` holds, and it is nonzero.
        let nan = fold(
            BinOp::Div,
            long_double("0.0"),
            long_double("0.0"),
            false,
            false,
        );
        assert!(truth(fold(BinOp::Ne, nan, nan, false, false)));
        for op in [BinOp::Eq, BinOp::Lt, BinOp::Gt, BinOp::Le, BinOp::Ge] {
            assert!(!truth(fold(op, nan, one, false, false)), "{op:?}");
        }
        assert!(truth(fold(BinOp::LogicalAnd, nan, one, false, false)));
    }

    /// An integer beside a long double converts exactly, by its signedness:
    /// through `double` it lost what a `double` cannot hold.
    #[test]
    fn an_integer_beside_a_long_double_converts_exactly() {
        let _target = x87();
        let max = long_double("18446744073709551615.0");
        let sum = fold(
            BinOp::Add,
            IrConst::I64(-2),
            long_double("1.0"),
            true,
            false,
        );
        assert!(truth(fold(BinOp::Eq, sum, max, false, false)));
        let odd = IrConst::I64(9007199254740993);
        let kept = fold(BinOp::Add, odd, long_double("0.0"), false, false);
        assert!(truth(fold(
            BinOp::Eq,
            kept,
            long_double("9007199254740993.0"),
            false,
            false
        )));
        let min = fold(
            BinOp::Mul,
            IrConst::I64(i64::MIN),
            long_double("1.0"),
            false,
            false,
        );
        assert!(truth(fold(
            BinOp::Eq,
            min,
            long_double("-9223372036854775808.0"),
            false,
            false
        )));
        // A 128-bit integer: rounded once to the 64 bits of the format.
        let above = IrConst::I128(((1u128 << 127) + (1 << 63) + 1) as i128);
        let wide = fold(BinOp::Add, above, long_double("0.0"), true, false);
        let expect = IrConst::long_double_from_u128((1u128 << 127) + (1 << 64));
        assert!(truth(fold(BinOp::Eq, wide, expect, false, false)));
    }

    /// The dispatcher hands the signedness of each operand through.
    #[test]
    fn the_dispatcher_passes_operand_signedness_to_the_floating_fold() {
        let folded = eval_const_binop(
            &BinOp::Mul,
            &IrConst::I64(-1),
            &IrConst::F64(1.0),
            false,
            false,
            true,
            false,
        );
        assert_eq!(folded, Some(IrConst::F64(18446744073709551616.0)));
    }
}
