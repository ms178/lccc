//! Closed-form exit-value replacement for pure finite affine counting loops.
//!
//! When earlier optimization passes (inlining, `bit_idioms`, `simplify`, `dce`)
//! fold the body of a benchmark or driver loop down to pure integer counter
//! updates (`sum += k`, `i += s`) with no memory accesses, calls, volatile
//! operations, or inline assembly, leaving the O(N) loop intact wastes tens of
//! milliseconds executing `N` scalar increments at runtime (for example,
//! `count_observations.c::main`'s 134,217,728-iteration loop after `co_cap64`
//! folds to `1`).
//!
//! This pass proves an exact finite back-edge count `K` in modular `2^w`
//! integer arithmetic (valid under both default C and `-fwrapv`) for innermost
//! 1-block (`do-while`) and 2-block (`while`) natural loops, materializes the
//! closed-form exit values in the preheader, and redirects the preheader edge
//! straight to the loop exit so `cfg_simplify` removes the dead loop blocks.

use super::loop_analysis::{self, NaturalLoop};
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::source::Span;
use crate::common::types::IrType;
use crate::ir::analysis::CfgAnalysis;
use crate::ir::reexports::{
    BlockId, Instruction, IrBinOp, IrCmpOp, IrConst, IrFunction, Operand, Terminator, Value,
    replace_operand_value, replace_terminator_value,
};

#[derive(Clone, Copy, Debug)]
struct AffinePhi {
    phi_val: Value,
    step_val: Value,
    ty: IrType,
    bits: u32,
    init: Operand,
    delta_u64: u64,
}

#[derive(Clone, Copy, Debug)]
struct LiveOutExpr {
    phi_idx: usize,
    extra_step: bool,
    out_ty: IrType,
}

pub(crate) fn run_function(func: &mut IrFunction) -> usize {
    if func.is_declaration || func.blocks.len() < 2 {
        return 0;
    }
    let mut rewrites = 0usize;
    // Bounded fixpoint so collapsing an inner pure counting loop can expose an
    // enclosing pure counting loop in the same pass invocation if CFG cleanup
    // already merged its blocks.
    for _ in 0..8 {
        let cfg = CfgAnalysis::build(func);
        let loops = loop_analysis::merge_loops_by_header(loop_analysis::find_natural_loops(
            cfg.num_blocks,
            &cfg.preds,
            &cfg.succs,
            &cfg.idom,
        ));
        let mut changed_round = false;
        for lp in &loops {
            let innermost = !loops.iter().any(|o| {
                o.header != lp.header
                    && o.body.len() < lp.body.len()
                    && o.body.iter().all(|b| lp.body.contains(b))
            });
            if !innermost {
                continue;
            }
            if try_collapse_loop(func, lp, &cfg) {
                rewrites += 1;
                changed_round = true;
                break;
            }
        }
        if !changed_round {
            break;
        }
    }
    rewrites
}

fn int_bits(ty: IrType) -> Option<u32> {
    match ty {
        IrType::I8 | IrType::U8 => Some(8),
        IrType::I16 | IrType::U16 => Some(16),
        IrType::I32 | IrType::U32 => Some(32),
        IrType::I64 | IrType::U64 => Some(64),
        _ => None,
    }
}

fn mask_w(v: u64, bits: u32) -> u64 {
    if bits >= 64 {
        v
    } else {
        v & ((1u64 << bits) - 1)
    }
}

fn to_signed_w(v: u64, bits: u32) -> i128 {
    let m = mask_w(v, bits);
    let sign_bit = 1u64 << (bits - 1);
    if (m & sign_bit) != 0 {
        i128::from(m) - (1i128 << bits)
    } else {
        i128::from(m)
    }
}

fn swap_cmp(op: IrCmpOp) -> IrCmpOp {
    match op {
        IrCmpOp::Eq => IrCmpOp::Eq,
        IrCmpOp::Ne => IrCmpOp::Ne,
        IrCmpOp::Slt => IrCmpOp::Sgt,
        IrCmpOp::Sle => IrCmpOp::Sge,
        IrCmpOp::Sgt => IrCmpOp::Slt,
        IrCmpOp::Sge => IrCmpOp::Sle,
        IrCmpOp::Ult => IrCmpOp::Ugt,
        IrCmpOp::Ule => IrCmpOp::Uge,
        IrCmpOp::Ugt => IrCmpOp::Ult,
        IrCmpOp::Uge => IrCmpOp::Ule,
    }
}

fn negate_cmp(op: IrCmpOp) -> IrCmpOp {
    match op {
        IrCmpOp::Eq => IrCmpOp::Ne,
        IrCmpOp::Ne => IrCmpOp::Eq,
        IrCmpOp::Slt => IrCmpOp::Sge,
        IrCmpOp::Sle => IrCmpOp::Sgt,
        IrCmpOp::Sgt => IrCmpOp::Sle,
        IrCmpOp::Sge => IrCmpOp::Slt,
        IrCmpOp::Ult => IrCmpOp::Uge,
        IrCmpOp::Ule => IrCmpOp::Ugt,
        IrCmpOp::Ugt => IrCmpOp::Ule,
        IrCmpOp::Uge => IrCmpOp::Ult,
    }
}

fn eval_cmp_w(op: IrCmpOp, bits: u32, lhs_u: u64, rhs_u: u64) -> bool {
    let a = mask_w(lhs_u, bits);
    let b = mask_w(rhs_u, bits);
    match op {
        IrCmpOp::Eq => a == b,
        IrCmpOp::Ne => a != b,
        IrCmpOp::Ult => a < b,
        IrCmpOp::Ule => a <= b,
        IrCmpOp::Ugt => a > b,
        IrCmpOp::Uge => a >= b,
        IrCmpOp::Slt => to_signed_w(a, bits) < to_signed_w(b, bits),
        IrCmpOp::Sle => to_signed_w(a, bits) <= to_signed_w(b, bits),
        IrCmpOp::Sgt => to_signed_w(a, bits) > to_signed_w(b, bits),
        IrCmpOp::Sge => to_signed_w(a, bits) >= to_signed_w(b, bits),
    }
}

/// Compute the smallest `k >= 0` for which `v(k) = (v0 + k * step_u) mod 2^bits`
/// violates `stay_op(v(k), bound_u)`. Returns `None` if the loop does not exit
/// monotonically without wrapping past the boundary.
fn compute_first_exit_k(
    stay_op: IrCmpOp,
    bits: u32,
    v0_raw: u64,
    step_raw: u64,
    bound_raw: u64,
) -> Option<u64> {
    let v0 = mask_w(v0_raw, bits);
    let step_u = mask_w(step_raw, bits);
    let bound_u = mask_w(bound_raw, bits);

    if !eval_cmp_w(stay_op, bits, v0, bound_u) {
        return Some(0);
    }
    if step_u == 0 {
        return None;
    }

    let s_step = to_signed_w(step_u, bits);
    let max_u = (1u128 << bits) - 1;
    let min_s = -(1i128 << (bits - 1));
    let max_s = (1i128 << (bits - 1)) - 1;

    let k_cand: u128 = match stay_op {
        IrCmpOp::Eq => 1,
        IrCmpOp::Ne => {
            if s_step > 0 && u128::from(bound_u) > u128::from(v0) {
                let dist = u128::from(bound_u) - u128::from(v0);
                let st = s_step as u128;
                if dist % st != 0 {
                    return None;
                }
                dist / st
            } else if s_step < 0 && u128::from(v0) > u128::from(bound_u) {
                let dist = u128::from(v0) - u128::from(bound_u);
                let down = (-s_step) as u128;
                if dist % down != 0 {
                    return None;
                }
                dist / down
            } else {
                return None;
            }
        }
        IrCmpOp::Ult | IrCmpOp::Ule => {
            if s_step <= 0 {
                return None;
            }
            let st = s_step as u128;
            let limit = if stay_op == IrCmpOp::Ult {
                u128::from(bound_u)
            } else {
                u128::from(bound_u) + 1
            };
            if u128::from(v0) >= limit || limit > max_u + 1 {
                return None;
            }
            let dist = limit - u128::from(v0);
            let k = (dist + st - 1) / st;
            if u128::from(v0).checked_add(k.checked_mul(st)?)? > max_u {
                return None;
            }
            k
        }
        IrCmpOp::Ugt | IrCmpOp::Uge => {
            if s_step >= 0 {
                return None;
            }
            let down = (-s_step) as u128;
            let dist = if stay_op == IrCmpOp::Ugt {
                u128::from(v0).checked_sub(u128::from(bound_u))?
            } else {
                u128::from(v0)
                    .checked_sub(u128::from(bound_u))?
                    .checked_add(1)?
            };
            let k = (dist + down - 1) / down;
            if k.checked_mul(down)? > u128::from(v0) {
                return None;
            }
            k
        }
        IrCmpOp::Slt | IrCmpOp::Sle => {
            if s_step <= 0 {
                return None;
            }
            let sv0 = to_signed_w(v0, bits);
            let sb = to_signed_w(bound_u, bits);
            let limit = if stay_op == IrCmpOp::Slt { sb } else { sb + 1 };
            if sv0 >= limit {
                return None;
            }
            let dist = (limit - sv0) as u128;
            let st = s_step as u128;
            let k = (dist + st - 1) / st;
            let end_s = sv0.checked_add(i128::try_from(k).ok()?.checked_mul(s_step)?)?;
            if end_s > max_s {
                return None;
            }
            k
        }
        IrCmpOp::Sgt | IrCmpOp::Sge => {
            if s_step >= 0 {
                return None;
            }
            let sv0 = to_signed_w(v0, bits);
            let sb = to_signed_w(bound_u, bits);
            let limit = if stay_op == IrCmpOp::Sgt { sb } else { sb - 1 };
            if sv0 <= limit {
                return None;
            }
            let dist = (sv0 - limit) as u128;
            let down = (-s_step) as u128;
            let k = (dist + down - 1) / down;
            let end_s = sv0.checked_add(i128::try_from(k).ok()?.checked_mul(s_step)?)?;
            if end_s < min_s {
                return None;
            }
            k
        }
    };

    let k = u64::try_from(k_cand).ok()?;
    let v_at_k = mask_w(
        v0.wrapping_add((u128::from(k).wrapping_mul(u128::from(step_u))) as u64),
        bits,
    );
    if eval_cmp_w(stay_op, bits, v_at_k, bound_u) {
        return None;
    }
    if k > 0 {
        let v_prev = mask_w(
            v0.wrapping_add((u128::from(k - 1).wrapping_mul(u128::from(step_u))) as u64),
            bits,
        );
        if !eval_cmp_w(stay_op, bits, v_prev, bound_u) {
            return None;
        }
    }
    Some(k)
}

fn resolve_loop_copy(defs: &FxHashMap<u32, &Instruction>, mut v: Value) -> Value {
    for _ in 0..16 {
        if let Some(Instruction::Copy {
            src: Operand::Value(inner),
            ..
        }) = defs.get(&v.0)
        {
            v = *inner;
        } else {
            break;
        }
    }
    v
}

fn try_collapse_loop(func: &mut IrFunction, lp: &NaturalLoop, cfg: &CfgAnalysis) -> bool {
    let h_idx = lp.header;
    let h_label = func.blocks[h_idx].label;
    let Some(pre_idx) = loop_analysis::find_preheader(h_idx, &lp.body, &cfg.preds) else {
        return false;
    };
    if !matches!(func.blocks[pre_idx].terminator, Terminator::Branch(lbl) if lbl == h_label) {
        return false;
    }
    let pre_label = func.blocks[pre_idx].label;

    // Recognize either 1-block do-while (`lp.body == {h_idx}`) or 2-block while
    // (`lp.body == {h_idx, latch_idx}`).
    let (is_do_while, latch_idx) = match lp.body.len() {
        1 => (true, h_idx),
        2 => {
            let Some(&other) = lp.body.iter().find(|&&b| b != h_idx) else {
                return false;
            };
            if cfg.preds.row(other) != [h_idx as u32]
                || !matches!(func.blocks[other].terminator, Terminator::Branch(lbl) if lbl == h_label)
            {
                return false;
            }
            (false, other)
        }
        _ => return false,
    };
    let latch_label = func.blocks[latch_idx].label;

    let Terminator::CondBranch {
        cond: Operand::Value(cond_val),
        true_label,
        false_label,
    } = func.blocks[h_idx].terminator
    else {
        return false;
    };
    if true_label == false_label {
        return false;
    }
    let cont_label = if is_do_while { h_label } else { latch_label };
    let (stay_on_true, exit_label) = if true_label == cont_label {
        (true, false_label)
    } else if false_label == cont_label {
        (false, true_label)
    } else {
        return false;
    };
    let Some(exit_idx) = func.blocks.iter().position(|b| b.label == exit_label) else {
        return false;
    };
    if lp.body.contains(&exit_idx) {
        return false;
    }

    // Purity scan and local instruction map over `lp.body`.
    let mut loop_defs: FxHashMap<u32, &Instruction> = FxHashMap::default();
    for &bi in &lp.body {
        for inst in &func.blocks[bi].instructions {
            let ok = match inst {
                Instruction::Phi { ty, .. } if bi == h_idx => int_bits(*ty).is_some(),
                Instruction::Copy { .. } => true,
                Instruction::Cast { from_ty, to_ty, .. } => {
                    int_bits(*from_ty).is_some() && int_bits(*to_ty).is_some()
                }
                Instruction::BinOp {
                    op: IrBinOp::Add | IrBinOp::Sub,
                    ty,
                    ..
                } => int_bits(*ty).is_some(),
                Instruction::Cmp { ty, .. } => int_bits(*ty).is_some(),
                _ => false,
            };
            if !ok {
                return false;
            }
            if let Some(d) = inst.dest() {
                if loop_defs.insert(d.0, inst).is_some() {
                    return false;
                }
            }
        }
    }

    // Extract affine header phis: `phi_next = phi (+|-) const`.
    let phis = collect_affine_phis(
        &func.blocks[h_idx].instructions,
        pre_label,
        latch_label,
        &loop_defs,
    );
    let Some(phis) = phis else {
        return false;
    };
    if phis.is_empty() {
        return false;
    }

    // Match exit `Cmp` on `(Trunc?)(iv_phi | iv_next)` vs constant bound.
    let k_backedges =
        match_exit_backedge_count(cond_val, stay_on_true, is_do_while, &phis, &loop_defs);
    let Some(k_backedges) = k_backedges else {
        return false;
    };

    // Classify every value defined in `lp.body` that has a use outside `lp.body`
    // (including exit-block Phis incoming from `h_label`).
    let Some(live_outs) =
        classify_live_outs(func, &lp.body, h_label, is_do_while, &phis, &loop_defs)
    else {
        return false;
    };

    // Materialize closed-form values at the end of `pre_idx` and rewrite uses.
    apply_closed_form(
        func,
        &lp.body,
        pre_idx,
        pre_label,
        h_label,
        exit_idx,
        exit_label,
        k_backedges,
        &phis,
        &live_outs,
    );
    true
}

fn collect_affine_phis(
    h_insts: &[Instruction],
    pre_label: BlockId,
    latch_label: BlockId,
    loop_defs: &FxHashMap<u32, &Instruction>,
) -> Option<Vec<AffinePhi>> {
    let mut phis = Vec::new();
    for inst in h_insts {
        let Instruction::Phi { dest, ty, incoming } = inst else {
            continue;
        };
        let bits = int_bits(*ty)?;
        if incoming.len() != 2 {
            return None;
        }
        let mut init_op = None;
        let mut back_op = None;
        for (op, blk) in incoming {
            if *blk == pre_label && init_op.is_none() {
                init_op = Some(*op);
            } else if *blk == latch_label && back_op.is_none() {
                back_op = Some(*op);
            } else {
                return None;
            }
        }
        let init = init_op?;
        let Operand::Value(raw_back) = back_op? else {
            return None;
        };
        let step_val = resolve_loop_copy(loop_defs, raw_back);
        let delta_u64 = if step_val == *dest {
            0
        } else {
            match loop_defs.get(&step_val.0)? {
                Instruction::BinOp {
                    op: IrBinOp::Add,
                    lhs,
                    rhs,
                    ty: bty,
                    ..
                } if *bty == *ty => match (lhs, rhs) {
                    (Operand::Value(v), Operand::Const(c))
                    | (Operand::Const(c), Operand::Value(v))
                        if resolve_loop_copy(loop_defs, *v) == *dest =>
                    {
                        mask_w(c.to_i64()? as u64, bits)
                    }
                    _ => return None,
                },
                Instruction::BinOp {
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(v),
                    rhs: Operand::Const(c),
                    ty: bty,
                    ..
                } if *bty == *ty && resolve_loop_copy(loop_defs, *v) == *dest => {
                    mask_w((c.to_i64()? as u64).wrapping_neg(), bits)
                }
                _ => return None,
            }
        };
        phis.push(AffinePhi {
            phi_val: *dest,
            step_val,
            ty: *ty,
            bits,
            init,
            delta_u64,
        });
    }
    Some(phis)
}

fn match_exit_backedge_count(
    cond_val: Value,
    stay_on_true: bool,
    is_do_while: bool,
    phis: &[AffinePhi],
    loop_defs: &FxHashMap<u32, &Instruction>,
) -> Option<u64> {
    let cmp_v = resolve_loop_copy(loop_defs, cond_val);
    let Instruction::Cmp {
        op: raw_op,
        lhs: raw_lhs,
        rhs: raw_rhs,
        ty: cmp_ty,
        ..
    } = *loop_defs.get(&cmp_v.0)?
    else {
        return None;
    };
    let cmp_bits = int_bits(*cmp_ty)?;
    let (op, var_val, bound_c) = match (raw_lhs, raw_rhs) {
        (Operand::Value(v), Operand::Const(c)) => (*raw_op, *v, *c),
        (Operand::Const(c), Operand::Value(v)) => (swap_cmp(*raw_op), *v, *c),
        _ => return None,
    };
    let bound_u = mask_w(bound_c.to_i64()? as u64, cmp_bits);
    let stay_op = if stay_on_true { op } else { negate_cmp(op) };

    // Peel at most one narrowing/same-width integer `Cast` (`from_bits >= cmp_bits`).
    let mut cur = resolve_loop_copy(loop_defs, var_val);
    if let Some(Instruction::Cast {
        src: Operand::Value(inner),
        from_ty,
        to_ty,
        ..
    }) = loop_defs.get(&cur.0)
    {
        let from_bits = int_bits(*from_ty)?;
        let to_bits = int_bits(*to_ty)?;
        if to_bits != cmp_bits || from_bits < cmp_bits {
            return None;
        }
        cur = resolve_loop_copy(loop_defs, *inner);
    }

    let (phi, pre_stepped) = phis.iter().find_map(|p| {
        if p.bits < cmp_bits {
            return None;
        }
        if cur == p.phi_val {
            Some((p, false))
        } else if is_do_while && cur == p.step_val {
            Some((p, true))
        } else {
            None
        }
    })?;

    let Operand::Const(init_c) = phi.init else {
        return None;
    };
    let init_u = mask_w(init_c.to_i64()? as u64, phi.bits);
    let v0 = if pre_stepped {
        mask_w(init_u.wrapping_add(phi.delta_u64), cmp_bits)
    } else {
        mask_w(init_u, cmp_bits)
    };
    let step_u = mask_w(phi.delta_u64, cmp_bits);
    compute_first_exit_k(stay_op, cmp_bits, v0, step_u, bound_u)
}

fn classify_live_outs(
    func: &IrFunction,
    loop_body: &FxHashSet<usize>,
    h_label: BlockId,
    is_do_while: bool,
    phis: &[AffinePhi],
    loop_defs: &FxHashMap<u32, &Instruction>,
) -> Option<Vec<(Value, LiveOutExpr)>> {
    let mut needed: FxHashSet<u32> = FxHashSet::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        if loop_body.contains(&bi) {
            continue;
        }
        for inst in &block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                for (op, blk) in incoming {
                    if let Operand::Value(v) = op {
                        if loop_defs.contains_key(&v.0) {
                            if *blk != h_label {
                                return None;
                            }
                            needed.insert(v.0);
                        }
                    }
                }
            } else {
                for u in inst.used_values() {
                    if loop_defs.contains_key(&u) {
                        needed.insert(u);
                    }
                }
            }
        }
        for u in block.terminator.used_values() {
            if loop_defs.contains_key(&u) {
                needed.insert(u);
            }
        }
    }

    let mut out = Vec::with_capacity(needed.len());
    let mut sorted_ids: Vec<u32> = needed.into_iter().collect();
    sorted_ids.sort_unstable();
    for vid in sorted_ids {
        let orig = Value(vid);
        let mut cur = resolve_loop_copy(loop_defs, orig);
        let mut cast_to: Option<IrType> = None;
        if let Some(Instruction::Cast {
            src: Operand::Value(inner),
            from_ty,
            to_ty,
            ..
        }) = loop_defs.get(&cur.0)
        {
            if int_bits(*from_ty)? < int_bits(*to_ty)? {
                return None;
            }
            cast_to = Some(*to_ty);
            cur = resolve_loop_copy(loop_defs, *inner);
        }
        let (phi_idx, extra_step) = phis.iter().enumerate().find_map(|(idx, p)| {
            if cur == p.phi_val {
                Some((idx, false))
            } else if is_do_while && cur == p.step_val {
                Some((idx, true))
            } else {
                None
            }
        })?;
        let out_ty = cast_to.unwrap_or(phis[phi_idx].ty);
        out.push((
            orig,
            LiveOutExpr {
                phi_idx,
                extra_step,
                out_ty,
            },
        ));
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn apply_closed_form(
    func: &mut IrFunction,
    loop_body: &FxHashSet<usize>,
    pre_idx: usize,
    pre_label: BlockId,
    h_label: BlockId,
    exit_idx: usize,
    exit_label: BlockId,
    k_backedges: u64,
    phis: &[AffinePhi],
    live_outs: &[(Value, LiveOutExpr)],
) {
    let mut next_vid = func.sound_next_value_id();
    let mut replacements: Vec<(Value, Value)> = Vec::with_capacity(live_outs.len());
    let mut new_pre_insts: Vec<Instruction> = Vec::new();

    for &(old_val, expr) in live_outs {
        let p = &phis[expr.phi_idx];
        let total_steps = u128::from(k_backedges) + u128::from(u8::from(expr.extra_step));
        let out_bits = int_bits(expr.out_ty).unwrap_or(p.bits);
        let total_delta = mask_w(
            total_steps.wrapping_mul(u128::from(p.delta_u64)) as u64,
            p.bits,
        );

        let closed_val = match p.init {
            Operand::Const(c) => {
                let init_u = mask_w(c.to_i64().unwrap_or(0) as u64, p.bits);
                let final_u = mask_w(init_u.wrapping_add(total_delta), out_bits);
                let dest = Value(next_vid);
                next_vid = next_vid.saturating_add(1);
                new_pre_insts.push(Instruction::Copy {
                    dest,
                    src: Operand::Const(IrConst::from_i64(final_u as i64, expr.out_ty)),
                });
                dest
            }
            Operand::Value(init_v) => {
                let sum_v = if total_delta == 0 {
                    init_v
                } else {
                    let dest = Value(next_vid);
                    next_vid = next_vid.saturating_add(1);
                    new_pre_insts.push(Instruction::BinOp {
                        dest,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(init_v),
                        rhs: Operand::Const(IrConst::from_i64(total_delta as i64, p.ty)),
                        ty: p.ty,
                    });
                    dest
                };
                if expr.out_ty == p.ty {
                    sum_v
                } else {
                    let dest = Value(next_vid);
                    next_vid = next_vid.saturating_add(1);
                    new_pre_insts.push(Instruction::Cast {
                        dest,
                        src: Operand::Value(sum_v),
                        from_ty: p.ty,
                        to_ty: expr.out_ty,
                    });
                    dest
                }
            }
        };
        replacements.push((old_val, closed_val));
    }

    if !new_pre_insts.is_empty() {
        let insert_at = func.blocks[pre_idx].instructions.len();
        func.blocks[pre_idx].insert_insts(insert_at, new_pre_insts, Span::dummy());
    }
    func.blocks[pre_idx].terminator = Terminator::Branch(exit_label);
    func.next_value_id = func.next_value_id.max(next_vid);

    for inst in &mut func.blocks[exit_idx].instructions {
        if let Instruction::Phi { incoming, .. } = inst {
            for (_, blk) in incoming.iter_mut() {
                if *blk == h_label {
                    *blk = pre_label;
                }
            }
        }
    }

    for (bi, block) in func.blocks.iter_mut().enumerate() {
        if loop_body.contains(&bi) || bi == pre_idx {
            continue;
        }
        for &(old_v, new_v) in &replacements {
            for inst in &mut block.instructions {
                replace_operand_value(inst, old_v, Operand::Value(new_v));
            }
            replace_terminator_value(&mut block.terminator, old_v, Operand::Value(new_v));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::reexports::BasicBlock;

    #[test]
    fn exit_k_math_covers_unsigned_signed_and_wrapping_refusals() {
        // `for (u32 i = 0; i < 134217728; ++i)` -> 134217728 back-edges.
        assert_eq!(
            compute_first_exit_k(IrCmpOp::Ult, 32, 0, 1, 134_217_728),
            Some(134_217_728)
        );
        // Rotated `do { ++r11; } while ((u32)r11 < 134217728)` -> v0=1, 134217727 back-edges.
        assert_eq!(
            compute_first_exit_k(IrCmpOp::Ult, 32, 1, 1, 134_217_728),
            Some(134_217_727)
        );
        // `for (u8 i = 0; i <= 255; ++i)` never exits (wraps u8).
        assert_eq!(compute_first_exit_k(IrCmpOp::Ule, 8, 0, 1, 255), None);
        // `for (u32 i = 0; i != 10; i += 4)` wraps instead of hitting 10 -> refuse.
        assert_eq!(compute_first_exit_k(IrCmpOp::Ne, 32, 0, 4, 10), None);
        // `for (u32 i = 0; i != 12; i += 4)` -> 3 steps.
        assert_eq!(compute_first_exit_k(IrCmpOp::Ne, 32, 0, 4, 12), Some(3));
        // Signed countdown `for (i32 i = 10; i > -5; i -= 3)` -> dist=15, k=5.
        assert_eq!(
            compute_first_exit_k(
                IrCmpOp::Sgt,
                32,
                10,
                (-3i32 as u32) as u64,
                (-5i32 as u32) as u64
            ),
            Some(5)
        );
    }

    #[test]
    fn collapses_rotated_trunc_compare_counting_loop() {
        let mk_block = |id: u32, insts: Vec<Instruction>, term: Terminator| BasicBlock {
            label: BlockId(id),
            instructions: insts,
            terminator: term,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        };
        let mut func = IrFunction::new("f".to_string(), IrType::U64, vec![], false);
        let b0 = mk_block(0, vec![], Terminator::Branch(BlockId(1)));
        let b1 = mk_block(
            1,
            vec![
                Instruction::Phi {
                    dest: Value(0),
                    ty: IrType::U64,
                    incoming: vec![
                        (Operand::Const(IrConst::I64(0)), BlockId(0)),
                        (Operand::Value(Value(1)), BlockId(1)),
                    ],
                },
                Instruction::BinOp {
                    dest: Value(1),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I64(1)),
                    ty: IrType::U64,
                },
                Instruction::Cast {
                    dest: Value(2),
                    src: Operand::Value(Value(1)),
                    from_ty: IrType::U64,
                    to_ty: IrType::U32,
                },
                Instruction::Cmp {
                    dest: Value(3),
                    op: IrCmpOp::Ult,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::from_i64(134_217_728, IrType::U32)),
                    ty: IrType::U32,
                },
            ],
            Terminator::CondBranch {
                cond: Operand::Value(Value(3)),
                true_label: BlockId(1),
                false_label: BlockId(2),
            },
        );
        let b2 = mk_block(
            2,
            vec![],
            Terminator::Return(Some(Operand::Value(Value(1)))),
        );

        func.blocks = vec![b0, b1, b2];
        func.next_value_id = 4;

        assert_eq!(run_function(&mut func), 1);
        assert!(matches!(
            func.blocks[0].terminator,
            Terminator::Branch(BlockId(2))
        ));
        assert!(matches!(
            func.blocks[0].instructions.as_slice(),
            [Instruction::Copy {
                dest: Value(4),
                src: Operand::Const(IrConst::I64(134_217_728)),
            }]
        ));
        assert!(matches!(
            func.blocks[2].terminator,
            Terminator::Return(Some(Operand::Value(Value(4))))
        ));
    }
}
