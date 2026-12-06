//! Observe an unsigned quotient without computing it.
//!
//! For nonzero y and a power of two T = 2^k:
//!   floor(x / y) >= T  iff  x >= T*y  iff  floor(x / T) >= y.
//! The middle product is mathematical, not a wrapping machine operation. The
//! final form uses only a bounded logical shift, so it also works when T*y
//! would overflow. Require a private quotient and an explicit nonzero fact;
//! do not infer nonzero from division's undefined domain.
use super::*;

pub(super) fn fold(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
    fresh: Value,
) -> Option<Vec<Instruction>> {
    let Instruction::Cmp {
        dest,
        op,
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
    let width = ty.size() * 8;
    let full = u64::MAX >> (64 - width);
    for (quotient, bound, predicate) in [(*lhs, *rhs, *op), (*rhs, *lhs, op.swapped())] {
        let Some(bound) = const_in_ring(bound, width) else {
            continue;
        };
        let (threshold, above) = match predicate {
            IrCmpOp::Uge => (bound, true),
            IrCmpOp::Ult => (bound, false),
            IrCmpOp::Ugt | IrCmpOp::Ule => {
                let Some(next) = bound.checked_add(1).filter(|&n| n <= full) else {
                    continue;
                };
                (next, predicate == IrCmpOp::Ugt)
            }
            _ => continue,
        };
        // Leave quotient-zero observations and non-power-of-two thresholds
        // to their existing owners. k is in 1..width, never an overshift.
        if threshold < 2 || !threshold.is_power_of_two() {
            continue;
        }
        if !matches!(quotient, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&1)) {
            continue;
        }
        let Some(Instruction::BinOp {
            op: IrBinOp::UDiv,
            lhs: dividend,
            rhs: divisor,
            ty: word,
            ..
        }) = cx.def(quotient)
        else {
            continue;
        };
        if word != ty || cx.known(*divisor, *ty, facts, 8).1 == 0 {
            continue;
        }
        return Some(vec![
            bin(
                fresh,
                IrBinOp::LShr,
                *dividend,
                constant(u64::from(threshold.trailing_zeros()), *ty),
                *ty,
            ),
            Instruction::Cmp {
                dest: *dest,
                op: if above { IrCmpOp::Uge } else { IrCmpOp::Ult },
                lhs: Operand::Value(fresh),
                rhs: *divisor,
                ty: *ty,
            },
        ]);
    }
    None
}

#[cfg(test)]
#[path = "bit_idioms_quotient_observe_tests.rs"]
mod tests;
