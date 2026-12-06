//! Observe an unsigned quotient without computing it.
//!
//! For nonzero y and a power of two T = 2^k:
//!   floor(x / y) >= T  iff  x >= T*y  iff  floor(x / T) >= y.
//! The middle product is mathematical, not a wrapping machine operation. The
//! final form uses only a bounded logical shift, so it also works when T*y
//! would overflow. Require a private quotient and an explicit nonzero fact;
//! do not infer nonzero from division's undefined domain.
//!
//! When k == 0 (T == 1) the shift is a no-op, so the dividend is compared
//! directly — no shift instruction is emitted at all.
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
        // k == 0 (T == 1) is allowed: the shift amount is zero and the
        // dividend is compared directly, so no shift instruction is emitted.
        // k is in 0..width-1, never an overshift.
        if threshold < 1 || !threshold.is_power_of_two() {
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
        let k = u64::from(threshold.trailing_zeros());
        let mut out = Vec::new();
        let cmp_lhs = if k == 0 {
            // Shift-by-zero is a no-op; compare the dividend directly.
            *dividend
        } else {
            out.push(bin(
                fresh,
                IrBinOp::LShr,
                *dividend,
                constant(k, *ty),
                *ty,
            ));
            Operand::Value(fresh)
        };
        out.push(Instruction::Cmp {
            dest: *dest,
            op: if above { IrCmpOp::Uge } else { IrCmpOp::Ult },
            lhs: cmp_lhs,
            rhs: *divisor,
            ty: *ty,
        });
        return Some(out);
    }
    None
}

#[cfg(test)]
#[path = "bit_idioms_quotient_observe_tests.rs"]
mod tests;
