//! Fold a private one-hot-or-zero value ORed with its unsigned negation.
//!
//! Keep the original bounded count and its type. No LLVM poison, no-wrap or
//! out-of-range-shift assumptions are imported. The shift and negation must
//! die so that the rewrite cannot add work beside a shared producer.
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

pub(super) fn fold(inst: &Instruction, cx: &Context<'_>) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::Or,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !scalar(*ty) || !ty.is_unsigned() {
        return None;
    }
    // For a power of two OR ZERO p, p | -p == -p. A bounded shift of a
    // one-hot constant remains power-of-two-or-zero even when its set bit
    // shifts out. In the unsigned ring, -(c << n) == (-c) << n.
    // Do not invent a signed left shift of a negative constant.
    //
    // The related XOR and shifted-field extraction identities are not
    // included: scalar-call pricing found regressions despite smaller code.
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
        return Some(vec![bin(
            *dest,
            IrBinOp::Shl,
            constant(c.wrapping_neg(), *ty),
            count,
            *ty,
        )]);
    }
    None
}

#[cfg(test)]
#[path = "bit_idioms_shift_algebra_tests.rs"]
mod tests;
