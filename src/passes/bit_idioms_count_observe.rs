//! Observe scalar counts under bounded, consumer-local bit facts. Count
//! outputs lie in 0..=64, so explicit scalar integer casts preserve them.
//! No producer is mutated, moved, cloned or made nonzero by assumption.
use super::*;

fn scan(
    cx: &Context<'_>,
    value: Operand,
    result_width: usize,
    depth: u8,
) -> Option<(IrUnaryOp, Operand, IrType)> {
    if depth == 0 || !matches!(result_width, 8 | 16 | 32 | 64) {
        return None;
    }
    match cx.def(value)? {
        Instruction::Copy { src, .. } => scan(cx, *src, result_width, depth - 1),
        Instruction::Cast {
            src,
            from_ty,
            to_ty,
            ..
        } if scalar(*to_ty) && to_ty.size() * 8 == result_width && scalar(*from_ty) => {
            scan(cx, *src, from_ty.size() * 8, depth - 1)
        }
        Instruction::UnaryOp { op, src, ty, .. }
            if scalar(*ty)
                && matches!(
                    op,
                    IrUnaryOp::Popcount
                        | IrUnaryOp::Clz
                        | IrUnaryOp::Ctz
                        | IrUnaryOp::ClzNonZero
                        | IrUnaryOp::CtzNonZero
                ) =>
        {
            Some((*op, *src, *ty))
        }
        _ => None,
    }
}

fn bounds(cx: &Context<'_>, value: Operand, ty: IrType, facts: &Facts) -> Option<(u64, u64)> {
    if !scalar(ty) {
        return None;
    }
    let (op, src, word) = scan(cx, value, ty.size() * 8, 8)?;
    let width = word.size() * 8;
    let mask = u64::MAX >> (64 - width);
    let (zero, one) = cx.known(src, word, facts, 8);
    if zero & one != 0 {
        return None; // Contradictory facts are not a license to pick a value.
    }
    // Do not derive a nonzero scan's range from its undefined-at-zero
    // contract. Demand an actual known-one bit in this observation's scope.
    if matches!(op, IrUnaryOp::ClzNonZero | IrUnaryOp::CtzNonZero) && one == 0 {
        return None;
    }
    let possible = mask & !zero;
    let leading = |n: u64| u64::from(n.leading_zeros()) - (64 - width) as u64;
    let trailing = |n: u64| u64::from(n.trailing_zeros()).min(width as u64);
    Some(match op {
        IrUnaryOp::Popcount => (
            u64::from(one.count_ones()),
            u64::from(possible.count_ones()),
        ),
        IrUnaryOp::Clz | IrUnaryOp::ClzNonZero => (leading(possible), leading(one)),
        IrUnaryOp::Ctz | IrUnaryOp::CtzNonZero => (trailing(possible), trailing(one)),
        _ => return None,
    })
}

// A count whose bounds meet is that number: `ctz(x | 1)` is 0, `clz(x |
// MSB)` is 0, `ctz(x << 3 | 8)` is 3, and `ctz(x)` behind `(x & 7) == 4` is
// 2. What pins it is a known bit of the operand where the count stands (its
// own structure, or the one edge this block is entered by), never the
// undefined-at-zero contract of a nonzero scan: `bounds` wants the one bit.
// The instruction is replaced where it is; no other value is touched, and
// the operand lives on only if something else reads it.
pub(super) fn exact(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
) -> Option<Vec<Instruction>> {
    let Instruction::UnaryOp { dest, ty, .. } = inst else {
        return None;
    };
    let (lo, hi) = bounds(cx, Operand::Value(*dest), *ty, facts)?;
    (lo == hi).then(|| copy(*dest, constant(lo, *ty)))
}

// Unary count `ty` describes the input word. Frontend C builtins may
// consume its result as I32 even for U64 inputs, without an explicit cast.
// All admitted carriers preserve 0..=64; keep source width separate.
fn source_zero(cx: &Context<'_>, src: Operand, ty: IrType, facts: &Facts) -> Option<bool> {
    for &(value, width, zero, one) in &facts.0 {
        let Some((IrUnaryOp::Popcount, input, word)) = scan(cx, value, width, 8) else {
            continue;
        };
        if input != src || word != ty || zero & one != 0 {
            continue;
        }
        if one != 0 {
            return Some(false);
        }
        if zero == u64::MAX >> (64 - width) {
            return Some(true);
        }
    }
    None
}

pub(super) fn comparison(
    cx: &Context<'_>,
    op: IrCmpOp,
    lhs: Operand,
    rhs: Operand,
    ty: IrType,
    facts: &Facts,
) -> Option<bool> {
    if !scalar(ty) {
        return None;
    }
    for (value, constant_operand, op) in [(lhs, rhs, op), (rhs, lhs, op.swapped())] {
        let Some(k) = const_in_ring(constant_operand, ty.size() * 8) else {
            continue;
        };
        if k == 0
            && matches!(op, IrCmpOp::Eq | IrCmpOp::Ne)
            && let Some(is_zero) = source_zero(cx, value, ty, facts)
        {
            return Some(is_zero == (op == IrCmpOp::Eq));
        }
        let Some((lo, hi)) = bounds(cx, value, ty, facts) else {
            continue;
        };
        if matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
            if lo == hi {
                return Some(compare(op, lo, k, ty.size() * 8));
            }
            if k < lo || k > hi {
                return Some(op == IrCmpOp::Ne);
            }
        } else {
            // Every ordered predicate is monotone on this nonnegative,
            // nonwrapping interval, even for a negative signed constant.
            let a = compare(op, lo, k, ty.size() * 8);
            let b = compare(op, hi, k, ty.size() * 8);
            if a == b {
                return Some(a);
            }
        }
    }
    None
}

// Fold only a terminal observation certified by this block's unique incoming
// edge. Return a constant condition, not a new CFG edge: normal CFG cleanup
// owns successor/PHI maintenance after the frozen-definition sweep.
pub(super) fn branch(cond: Operand, cx: &Context<'_>, facts: &Facts, depth: u8) -> Option<bool> {
    if depth == 0 {
        return None;
    }
    let inst = cx.def(cond)?;
    match inst {
        Instruction::Copy { src, .. } => branch(*src, cx, facts, depth - 1),
        Instruction::Cmp {
            op, lhs, rhs, ty, ..
        } => comparison(cx, *op, *lhs, *rhs, *ty, facts),
        _ => {
            let ty = inst.result_type()?;
            if !scalar(ty) {
                return None;
            }
            source_zero(cx, cond, ty, facts).map(|zero| !zero)
        }
    }
}

fn is_private_scan_chain(cx: &Context<'_>, mut cursor: Operand) -> bool {
    for _ in 0..8 {
        if !matches!(cursor, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&1)) {
            return false;
        }
        match cx.def(cursor) {
            Some(Instruction::Copy { src, .. }) | Some(Instruction::Cast { src, .. }) => {
                cursor = *src
            }
            Some(Instruction::UnaryOp { .. }) => return true,
            _ => return false,
        }
    }
    false
}

/// `(x >> ctz(x)) == 0 / != 0` and `(x << clz(x)) == 0 / != 0` reduce to
/// `x == 0 / != 0`: for any nonzero `x`, the shifted-to-boundary set bit
/// remains 1 so the result is nonzero; for `x == 0`, shifting zero yields zero.
fn fold_exact_shift_zero_cmp(inst: &Instruction, cx: &Context<'_>) -> Option<Vec<Instruction>> {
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
    if !scalar(*ty) || !matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
        return None;
    }
    let width = ty.size() * 8;
    let val = if const_in_ring(*rhs, width) == Some(0) {
        *lhs
    } else if const_in_ring(*lhs, width) == Some(0) {
        *rhs
    } else {
        return None;
    };
    let Operand::Value(sv) = val else {
        return None;
    };
    if cx.uses.get(sv.0 as usize) != Some(&1) {
        return None;
    }
    let Instruction::BinOp {
        op: shift_op @ (IrBinOp::LShr | IrBinOp::Shl),
        lhs: x,
        rhs: cnt,
        ty: word,
        ..
    } = cx.def(val)?
    else {
        return None;
    };
    if word != ty || !is_private_scan_chain(cx, *cnt) {
        return None;
    }
    let cnt_bits = cx.def(*cnt)?.result_type()?.size() * 8;
    let (kind, src, scan_word) = scan(cx, *cnt, cnt_bits, 8)?;
    if src != *x || scan_word != *word {
        return None;
    }
    let matches_dir = (*shift_op == IrBinOp::LShr
        && matches!(kind, IrUnaryOp::Ctz | IrUnaryOp::CtzNonZero))
        || (*shift_op == IrBinOp::Shl
            && matches!(kind, IrUnaryOp::Clz | IrUnaryOp::ClzNonZero));
    if !matches_dir {
        return None;
    }
    Some(vec![Instruction::Cmp {
        dest: *dest,
        op: *op,
        lhs: *x,
        rhs: constant(0, *word),
        ty: *word,
    }])
}

/// Ordered constant threshold on `clz(src)`:
/// `clz(src) >= m` (for `1 <= m < width`) holds iff the top `m` bits of `src`
/// are zero, i.e. `src <_u (1 << (width - m))` (and `m == width` iff `src == 0`).
/// Total `Clz` holds unconditionally; `ClzNonZero` requires a known-1 bit on `src`.
fn fold_clz_threshold_cmp(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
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
    if !scalar(*ty) || matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
        return None;
    }
    let ty_bits = ty.size() * 8;
    for (value, k_op, cmp_op) in [(*lhs, *rhs, *op), (*rhs, *lhs, op.swapped())] {
        let Some(k) = const_in_ring(k_op, ty_bits) else {
            continue;
        };
        if matches!(
            cmp_op,
            IrCmpOp::Slt | IrCmpOp::Sle | IrCmpOp::Sgt | IrCmpOp::Sge
        ) && (k >> (ty_bits - 1)) != 0
        {
            continue;
        }
        if !is_private_scan_chain(cx, value) {
            continue;
        }
        let Some((kind, src, word)) = scan(cx, value, ty_bits, 8) else {
            continue;
        };
        if !matches!(kind, IrUnaryOp::Clz | IrUnaryOp::ClzNonZero) {
            continue;
        }
        if kind == IrUnaryOp::ClzNonZero && cx.known(src, word, facts, 8).1 == 0 {
            continue;
        }
        let width = word.size() * 8;
        let (m, invert) = match cmp_op {
            IrCmpOp::Uge | IrCmpOp::Sge => (k, false),
            IrCmpOp::Ugt | IrCmpOp::Sgt => match k.checked_add(1) {
                Some(v) => (v, false),
                None => continue,
            },
            IrCmpOp::Ult | IrCmpOp::Slt => (k, true),
            IrCmpOp::Ule | IrCmpOp::Sle => match k.checked_add(1) {
                Some(v) => (v, true),
                None => continue,
            },
            _ => continue,
        };
        if m == 0 || m > width as u64 {
            continue;
        }
        let (new_op, bound) = if m == width as u64 {
            (if invert { IrCmpOp::Ne } else { IrCmpOp::Eq }, 0)
        } else {
            (
                if invert { IrCmpOp::Uge } else { IrCmpOp::Ult },
                1u64 << (width - m as usize),
            )
        };
        return Some(vec![Instruction::Cmp {
            dest: *dest,
            op: new_op,
            lhs: src,
            rhs: constant(bound, word),
            ty: word,
        }]);
    }
    None
}

// Bridge the frontend's input-word / I32-result distinction for exact
// zero/full observations. The existing same-width observation normalizer
// cannot express this type-changing comparison. Only private scan/cast/copy
// chains qualify: keep shared producers and their register lifetimes intact.
pub(super) fn fold(inst: &Instruction, cx: &Context<'_>) -> Option<Vec<Instruction>> {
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
    if !scalar(*ty) || !matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
        return None;
    }
    for (value, k) in [(*lhs, *rhs), (*rhs, *lhs)] {
        let Some(k) = const_in_ring(k, ty.size() * 8) else {
            continue;
        };
        let Some((kind, src, word)) = scan(cx, value, ty.size() * 8, 8) else {
            continue;
        };
        let width = word.size() * 8;
        let wanted = match kind {
            IrUnaryOp::Popcount if k == 0 => 0,
            IrUnaryOp::Popcount if k == width as u64 => u64::MAX >> (64 - width),
            IrUnaryOp::Clz | IrUnaryOp::Ctz if k == width as u64 => 0,
            _ => continue,
        };
        if is_private_scan_chain(cx, value) {
            return Some(vec![Instruction::Cmp {
                dest: *dest,
                op: *op,
                lhs: src,
                rhs: constant(wanted, word),
                ty: word,
            }]);
        }
    }
    fold_exact_shift_zero_cmp(inst, cx)
}

pub(super) fn fold_with_facts(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
) -> Option<Vec<Instruction>> {
    fold(inst, cx).or_else(|| fold_clz_threshold_cmp(inst, cx, facts))
}

#[cfg(test)]
#[path = "bit_idioms_count_observe_tests.rs"]
mod tests;
