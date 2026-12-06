//! Cancel bounded scalar shifts without manufacturing a variable mask.
//!
//! Keep the original count and its type. No LLVM poison, no-wrap or
//! out-of-range-shift assumptions are imported. Replacements leave shared
//! producers alone; private-use checks also prevent extra live computations.
use super::*;

fn bounded(count: Operand, ty: IrType, cx: &Context<'_>) -> bool {
    fixed_shift_count(count, ty.size() * 8).is_some()
        || shift_observe::bounded_count(count, cx, ty.size() * 8, 8).is_some()
}

fn used(op: Operand, count: u32, cx: &Context<'_>) -> bool {
    matches!(op, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&count))
}

fn negated(op: Operand, base: Operand, ty: IrType, cx: &Context<'_>) -> bool {
    match cx.def(op) {
        Some(Instruction::UnaryOp {
            op: IrUnaryOp::Neg,
            src,
            ty: word,
            ..
        }) => *src == base && same_width_scalar(*word, ty),
        Some(Instruction::BinOp {
            op: IrBinOp::Sub,
            lhs,
            rhs,
            ty: word,
            ..
        }) => {
            *rhs == base
                && same_width_scalar(*word, ty)
                && const_in_ring(*lhs, ty.size() * 8) == Some(0)
        }
        _ => false,
    }
}

pub(super) fn fold(inst: &Instruction, cx: &Context<'_>, fresh: Value) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !scalar(*ty) {
        return None;
    }
    if *op == IrBinOp::LShr {
        // (x & (mask << n)) >>u n == (x >>u n) & mask.
        // Bits lost by the left shift meet zero-fill from the right shift.
        // This works for sparse and runtime masks too, not just one-hot masks.
        let (a, b) = cx.binary(*lhs, IrBinOp::And, *ty)?;
        if !used(*lhs, 1, cx) || !bounded(*rhs, *ty, cx) {
            return None;
        }
        for (shift, x) in [(a, b), (b, a)] {
            if let Some((mask, count)) = cx.binary(shift, IrBinOp::Shl, *ty)
                && count == *rhs
                && used(shift, 1, cx)
            {
                return Some(vec![
                    bin(fresh, IrBinOp::LShr, x, count, *ty),
                    bin(*dest, IrBinOp::And, Operand::Value(fresh), mask, *ty),
                ]);
            }
        }
    } else if matches!(op, IrBinOp::Or | IrBinOp::Xor) && ty.is_unsigned() {
        // For a power of two OR ZERO p, p | -p == -p and p ^ -p == -2*p.
        // A bounded shift of a one-hot constant is power-of-two-or-zero even
        // when its set bit shifts out. Emit unsigned arithmetic only: do not
        // invent a signed left shift of a negative constant.
        for (power, neg) in [(*lhs, *rhs), (*rhs, *lhs)] {
            if !used(power, 2, cx) || !used(neg, 1, cx) || !negated(neg, power, *ty, cx) {
                continue;
            }
            let Some((base, count)) = cx.binary(power, IrBinOp::Shl, *ty) else {
                continue;
            };
            let Some(c) = const_in_ring(base, ty.size() * 8) else {
                continue;
            };
            if !c.is_power_of_two() || !bounded(count, *ty, cx) {
                continue;
            }
            let c = if *op == IrBinOp::Xor {
                c.wrapping_mul(2)
            } else {
                c
            };
            return Some(vec![bin(
                *dest,
                IrBinOp::Shl,
                constant(c.wrapping_neg(), *ty),
                count,
                *ty,
            )]);
        }
    }
    None
}

#[cfg(test)]
#[path = "bit_idioms_shift_algebra_tests.rs"]
mod tests;
