//! Compose scalar zero counts at a minimum consumer or across split low/high
//! half-word zero scans (`low ? ctz(low) : 32 + ctz(hi)` -> `ctz64(x)`).
//! Exact widths and use counts keep shared scans intact; no variable shifts or
//! vector costs enter.
use super::*;

fn count(cx: &Context<'_>, operand: Operand, ty: IrType) -> Option<(IrUnaryOp, Operand)> {
    match cx.def(operand)? {
        Instruction::UnaryOp { op, src, ty: t, .. }
            if *t == ty
                && matches!(
                    op,
                    IrUnaryOp::Clz | IrUnaryOp::ClzNonZero | IrUnaryOp::Ctz | IrUnaryOp::CtzNonZero
                ) =>
        {
            Some((*op, *src))
        }
        _ => None,
    }
}
fn uses(cx: &Context<'_>, operand: Operand, expected: u32) -> bool {
    matches!(operand, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&expected))
}
fn nonzero(op: IrUnaryOp) -> Option<IrUnaryOp> {
    match op {
        IrUnaryOp::Clz | IrUnaryOp::ClzNonZero => Some(IrUnaryOp::ClzNonZero),
        IrUnaryOp::Ctz | IrUnaryOp::CtzNonZero => Some(IrUnaryOp::CtzNonZero),
        _ => None,
    }
}

fn peel_copy_op(cx: &Context<'_>, mut op: Operand) -> Operand {
    for _ in 0..8 {
        if let Some(Instruction::Copy { src, .. }) = cx.def(op) {
            op = *src;
        } else {
            break;
        }
    }
    op
}

fn extract_low_half(
    cx: &Context<'_>,
    op: Operand,
    half_w: usize,
    full_w: usize,
) -> Option<Operand> {
    match cx.def(peel_copy_op(cx, op))? {
        Instruction::Cast {
            src,
            from_ty,
            to_ty,
            ..
        } if from_ty.is_integer()
            && to_ty.is_integer()
            && to_ty.size() * 8 == half_w
            && from_ty.size() * 8 == full_w =>
        {
            Some(peel_copy_op(cx, *src))
        }
        _ => None,
    }
}

fn extract_high_half(
    cx: &Context<'_>,
    op: Operand,
    half_w: usize,
    full_w: usize,
) -> Option<Operand> {
    let shr = extract_low_half(cx, op, half_w, full_w)?;
    match cx.def(shr)? {
        Instruction::BinOp {
            op: IrBinOp::LShr,
            lhs,
            rhs,
            ty,
            ..
        } if ty.is_integer()
            && ty.size() * 8 == full_w
            && fixed_shift_count(*rhs, full_w) == Some(half_w as u32) =>
        {
            Some(peel_copy_op(cx, *lhs))
        }
        _ => None,
    }
}

/// Fold `low != 0 ? ctz(low) : (half_w + ctz(hi))` -> `(ty)ctz_wide(x)` and
/// `hi != 0 ? clz(hi) : (half_w + clz(low))` -> `(ty)clz_wide(x)`.
fn fold_split_half(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
    fresh: Value,
) -> Option<Vec<Instruction>> {
    let Instruction::Select {
        dest,
        cond,
        true_val,
        false_val,
        ty,
    } = inst
    else {
        return None;
    };
    if !scalar(*ty) {
        return None;
    }
    let half_w = ty.size() * 8;
    let full_w = half_w * 2;
    let full_ty = match full_w {
        16 => IrType::U16,
        32 => IrType::U32,
        64 if crate::common::types::target_ptr_size() >= 8 => IrType::U64,
        _ => return None,
    };

    let (cond_subj, nz_arm, z_arm) = match cx.def(peel_copy_op(cx, *cond)) {
        Some(Instruction::Cmp {
            op: cmp_op @ (IrCmpOp::Ne | IrCmpOp::Eq | IrCmpOp::Ugt),
            lhs,
            rhs,
            ty: cty,
            ..
        }) if same_width_scalar(*cty, *ty) && uses(cx, *cond, 1) => {
            // The zero test must inspect the whole scanned half. Testing
            // only its low byte would mistake (for example) 0x0100 for zero
            // and select the other half's scan instead.
            let cw = cty.size() * 8;
            let subj = if const_in_ring(*rhs, cw) == Some(0) {
                *lhs
            } else if *cmp_op != IrCmpOp::Ugt && const_in_ring(*lhs, cw) == Some(0) {
                *rhs
            } else {
                return None;
            };
            if *cmp_op == IrCmpOp::Eq {
                (peel_copy_op(cx, subj), *false_val, *true_val)
            } else {
                (peel_copy_op(cx, subj), *true_val, *false_val)
            }
        }
        _ => (peel_copy_op(cx, *cond), *true_val, *false_val),
    };

    let nz_op = peel_copy_op(cx, nz_arm);
    let z_op = peel_copy_op(cx, z_arm);
    if !uses(cx, nz_op, 1) || !uses(cx, z_op, 1) {
        return None;
    }

    let Instruction::UnaryOp {
        op: op_a,
        src: part_a,
        ty: ty_a,
        ..
    } = cx.def(nz_op)?
    else {
        return None;
    };
    if !same_width_scalar(*ty_a, *ty) || peel_copy_op(cx, *part_a) != cond_subj {
        return None;
    }
    let is_ctz = matches!(op_a, IrUnaryOp::Ctz | IrUnaryOp::CtzNonZero);
    let is_clz = matches!(op_a, IrUnaryOp::Clz | IrUnaryOp::ClzNonZero);
    if !is_ctz && !is_clz {
        return None;
    }

    let Instruction::BinOp {
        op: add_op @ (IrBinOp::Add | IrBinOp::Or),
        lhs: z_lhs,
        rhs: z_rhs,
        ty: z_ty,
        ..
    } = cx.def(z_op)?
    else {
        return None;
    };
    if !same_width_scalar(*z_ty, *ty) {
        return None;
    }
    let scan_b = if const_in_ring(*z_rhs, half_w) == Some(half_w as u64) {
        *z_lhs
    } else if const_in_ring(*z_lhs, half_w) == Some(half_w as u64) {
        *z_rhs
    } else {
        return None;
    };
    let mut scan_b_peeled = peel_copy_op(cx, scan_b);
    if let Some(Instruction::Cast {
        src,
        from_ty,
        to_ty,
        ..
    }) = cx.def(scan_b_peeled)
        && same_width_scalar(*from_ty, *to_ty)
    {
        scan_b_peeled = peel_copy_op(cx, *src);
    }
    if !uses(cx, scan_b_peeled, 1) {
        return None;
    }
    let Instruction::UnaryOp {
        op: op_b,
        src: part_b,
        ty: ty_b,
        ..
    } = cx.def(scan_b_peeled)?
    else {
        return None;
    };
    if !same_width_scalar(*ty_b, *ty)
        || (is_ctz && !matches!(op_b, IrUnaryOp::Ctz | IrUnaryOp::CtzNonZero))
        || (is_clz && !matches!(op_b, IrUnaryOp::Clz | IrUnaryOp::ClzNonZero))
    {
        return None;
    }

    let (x_from_a, x_from_b) = if is_ctz {
        (
            extract_low_half(cx, *part_a, half_w, full_w)?,
            extract_high_half(cx, *part_b, half_w, full_w)?,
        )
    } else {
        (
            extract_high_half(cx, *part_a, half_w, full_w)?,
            extract_low_half(cx, *part_b, half_w, full_w)?,
        )
    };
    if x_from_a != x_from_b {
        return None;
    }
    let x = x_from_a;
    let x_nonzero = cx.known(x, full_ty, facts, 8).1 != 0;
    // `op_a` sits on the `part_a != 0` arm of the Select, so `CtzNonZero` /
    // `ClzNonZero` on `part_a` already agrees with total `Ctz` / `Clz` for all
    // `x` (including `x == 0`, which chooses `z_arm`). Only `op_b` + `Add`
    // determine the `x == 0` value (`half_w + half_w = full_w`).
    let zero_safe = matches!(op_b, IrUnaryOp::Ctz | IrUnaryOp::Clz) && *add_op == IrBinOp::Add;
    if !zero_safe && !x_nonzero {
        return None;
    }
    let wide_op = match (is_ctz, x_nonzero) {
        (true, true) => IrUnaryOp::CtzNonZero,
        (true, false) => IrUnaryOp::Ctz,
        (false, true) => IrUnaryOp::ClzNonZero,
        (false, false) => IrUnaryOp::Clz,
    };
    Some(vec![
        Instruction::UnaryOp {
            dest: fresh,
            op: wide_op,
            src: x,
            ty: full_ty,
        },
        Instruction::Cast {
            dest: *dest,
            src: Operand::Value(fresh),
            from_ty: full_ty,
            to_ty: *ty,
        },
    ])
}
pub(super) fn fold(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
    fresh: Value,
) -> Option<Vec<Instruction>> {
    if let Some(split) = fold_split_half(inst, cx, facts, fresh) {
        return Some(split);
    }
    let Instruction::Select {
        dest,
        cond,
        true_val,
        false_val,
        ty,
    } = inst
    else {
        return None;
    };
    if !scalar(*ty) || !uses(cx, *cond, 1) {
        return None;
    }
    let Instruction::Cmp {
        op,
        lhs,
        rhs,
        ty: cmp_ty,
        ..
    } = cx.def(*cond)?
    else {
        return None;
    };
    if cmp_ty != ty {
        return None;
    }
    let (low, high) = match op {
        IrCmpOp::Ult | IrCmpOp::Ule | IrCmpOp::Slt | IrCmpOp::Sle => (*lhs, *rhs),
        IrCmpOp::Ugt | IrCmpOp::Uge | IrCmpOp::Sgt | IrCmpOp::Sge => (*rhs, *lhs),
        _ => return None,
    };
    if *true_val != low || *false_val != high {
        return None;
    }
    for (a, b) in [(low, high), (high, low)] {
        let Some((op, x)) = count(cx, a, *ty) else {
            continue;
        };
        let nonzero_op = nonzero(op)?;
        // Both occurrences must belong to this comparison/select network.
        // A shared scan or comparison would make a second scan extra work.
        if !uses(cx, a, 2) {
            continue;
        }
        let width = ty.size() * 8;
        let (other, merged_op) = if let Some((other_op, y)) = count(cx, b, *ty) {
            if op != other_op || !uses(cx, b, 2) {
                continue;
            }
            let proven_nonzero = op == nonzero_op
                || cx.known(x, *ty, facts, 8).1 != 0
                || cx.known(y, *ty, facts, 8).1 != 0;
            (y, if proven_nonzero { nonzero_op } else { op })
        } else if let Some(cap) = const_in_ring(b, width) {
            // In particular reject negative signed constants and width-sized
            // shifts. Leading counts need width-1-cap, NOT width-cap.
            if cap >= width as u64 {
                continue;
            }
            let bit = if matches!(op, IrUnaryOp::Clz | IrUnaryOp::ClzNonZero) {
                width as u64 - 1 - cap
            } else {
                cap
            };
            (constant(1u64 << bit, *ty), nonzero_op)
        } else {
            continue;
        };
        return Some(vec![
            bin(fresh, IrBinOp::Or, x, other, *ty),
            Instruction::UnaryOp {
                dest: *dest,
                op: merged_op,
                src: Operand::Value(fresh),
                ty: *ty,
            },
        ]);
    }
    None
}

#[cfg(test)]
#[path = "bit_idioms_count_merge_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "bit_idioms_split_scan_tests.rs"]
mod split_tests;
