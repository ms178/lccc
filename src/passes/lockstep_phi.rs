//! Inductive lockstep-PHI equivalence for natural loops.
//!
//! When two integer loop-header `Phi` nodes in the same natural loop:
//! 1. enter the loop with identical values on every non-loop incoming edge, and
//! 2. under the inductive hypothesis that both hold the same value at header
//!    entry, evaluate to the exact same modular affine/constant expression on
//!    every reachable path to every active backedge,
//!
//! the two `Phi` nodes hold equal values on every iteration (and at every loop
//! exit). Replacing the second `Phi` with the first lets SCCP, constant
//! folding, CFG simplification, and redundant-load / write-only-global
//! elimination collapse lockstep state machines (for example SPSC ring FIFOs
//! whose producer and consumer advance together).

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::analysis::{CfgAnalysis, DominanceChecker, build_label_map};
use crate::ir::instruction::{
    BlockId, Instruction, Operand, Terminator, Value, replace_values_in_inst_map,
    replace_values_in_terminator_map,
};
use crate::ir::ops::{IrBinOp, IrCmpOp};
use crate::ir::reexports::IrFunction;
use crate::passes::gvn::find_multi_def_values;
use crate::passes::loop_analysis::{NaturalLoop, find_natural_loops};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SymVal {
    /// Exact value truncated to `bits` low bits.
    Const(u64, u8),
    /// `(canon_base + offset) mod 2^bits`.
    Affine(u32, u8, u64),
}

#[derive(Clone)]
struct HeaderPhi {
    inst_idx: usize,
    dest: Value,
    ty: IrType,
    bits: u8,
    incoming: Vec<(Operand, BlockId)>,
}

#[inline]
fn mask_for_bits(bits: u8) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

#[inline]
fn sext_to_i64(val: u64, bits: u8) -> i64 {
    if bits == 0 || bits >= 64 {
        val as i64
    } else {
        let shift = 64 - bits;
        ((val << shift) as i64) >> shift
    }
}

fn eval_operand(vals: &FxHashMap<u32, SymVal>, op: &Operand, ty: IrType) -> Option<SymVal> {
    if !ty.is_integer() || ty.size() == 0 || ty.size() > 8 {
        return None;
    }
    let bits = (ty.size() * 8) as u8;
    let mask = mask_for_bits(bits);
    match op {
        Operand::Const(c) => Some(SymVal::Const((c.to_i64()? as u64) & mask, bits)),
        Operand::Value(v) => match vals.get(&v.0).copied() {
            Some(SymVal::Const(c, cb)) if cb == bits => Some(SymVal::Const(c & mask, bits)),
            Some(SymVal::Affine(base, ab, off)) if ab == bits => {
                Some(SymVal::Affine(base, bits, off & mask))
            }
            _ => None,
        },
    }
}

fn eval_binop(op: IrBinOp, lhs: SymVal, rhs: SymVal, bits: u8) -> Option<SymVal> {
    let mask = mask_for_bits(bits);
    match (op, lhs, rhs) {
        (op, SymVal::Const(a, ab), SymVal::Const(b, bb)) if ab == bits && bb == bits => {
            let a = a & mask;
            let b = b & mask;
            let res = match op {
                IrBinOp::Add => a.wrapping_add(b),
                IrBinOp::Sub => a.wrapping_sub(b),
                IrBinOp::Mul => a.wrapping_mul(b),
                IrBinOp::And => a & b,
                IrBinOp::Or => a | b,
                IrBinOp::Xor => a ^ b,
                IrBinOp::Shl if b < u64::from(bits) => a.wrapping_shl(b as u32),
                IrBinOp::LShr if b < u64::from(bits) => a.wrapping_shr(b as u32),
                IrBinOp::AShr if b < u64::from(bits) => {
                    (sext_to_i64(a, bits).wrapping_shr(b as u32)) as u64
                }
                _ => return None,
            };
            Some(SymVal::Const(res & mask, bits))
        }
        (IrBinOp::Add, SymVal::Affine(base, ab, off), SymVal::Const(k, kb))
        | (IrBinOp::Add, SymVal::Const(k, kb), SymVal::Affine(base, ab, off))
            if ab == bits && kb == bits =>
        {
            Some(SymVal::Affine(base, bits, off.wrapping_add(k) & mask))
        }
        (IrBinOp::Sub, SymVal::Affine(base, ab, off), SymVal::Const(k, kb))
            if ab == bits && kb == bits =>
        {
            Some(SymVal::Affine(base, bits, off.wrapping_sub(k) & mask))
        }
        (IrBinOp::Sub, SymVal::Affine(b1, ab1, o1), SymVal::Affine(b2, ab2, o2))
            if b1 == b2 && ab1 == bits && ab2 == bits =>
        {
            Some(SymVal::Const(o1.wrapping_sub(o2) & mask, bits))
        }
        (IrBinOp::Xor, SymVal::Affine(b1, ab1, o1), SymVal::Affine(b2, ab2, o2))
            if b1 == b2 && ab1 == bits && ab2 == bits && (o1 & mask) == (o2 & mask) =>
        {
            Some(SymVal::Const(0, bits))
        }
        (IrBinOp::And, SymVal::Const(0, kb), _) | (IrBinOp::And, _, SymVal::Const(0, kb))
            if kb == bits =>
        {
            Some(SymVal::Const(0, bits))
        }
        _ => None,
    }
}

fn eval_cmp(op: IrCmpOp, lhs: SymVal, rhs: SymVal, bits: u8) -> Option<bool> {
    let mask = mask_for_bits(bits);
    match (lhs, rhs) {
        (SymVal::Const(a, ab), SymVal::Const(b, bb)) if ab == bits && bb == bits => {
            let ua = a & mask;
            let ub = b & mask;
            let sa = sext_to_i64(ua, bits);
            let sb = sext_to_i64(ub, bits);
            Some(match op {
                IrCmpOp::Eq => ua == ub,
                IrCmpOp::Ne => ua != ub,
                IrCmpOp::Slt => sa < sb,
                IrCmpOp::Sle => sa <= sb,
                IrCmpOp::Sgt => sa > sb,
                IrCmpOp::Sge => sa >= sb,
                IrCmpOp::Ult => ua < ub,
                IrCmpOp::Ule => ua <= ub,
                IrCmpOp::Ugt => ua > ub,
                IrCmpOp::Uge => ua >= ub,
            })
        }
        (SymVal::Affine(b1, ab1, o1), SymVal::Affine(b2, ab2, o2))
            if b1 == b2 && ab1 == bits && ab2 == bits =>
        {
            match op {
                IrCmpOp::Eq => Some((o1 & mask) == (o2 & mask)),
                IrCmpOp::Ne => Some((o1 & mask) != (o2 & mask)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn resolve_copy_root(op: &Operand, copy_src: &FxHashMap<u32, Operand>) -> Operand {
    let mut cur = *op;
    for _ in 0..8 {
        let Operand::Value(v) = cur else {
            break;
        };
        let Some(next) = copy_src.get(&v.0) else {
            break;
        };
        cur = *next;
    }
    cur
}

fn operands_same(a: &Operand, b: &Operand, bits: u8, copy_src: &FxHashMap<u32, Operand>) -> bool {
    let ra = resolve_copy_root(a, copy_src);
    let rb = resolve_copy_root(b, copy_src);
    match (ra, rb) {
        (Operand::Value(va), Operand::Value(vb)) => va == vb,
        (Operand::Const(ca), Operand::Const(cb)) => {
            let mask = mask_for_bits(bits);
            matches!(
                (ca.to_i64(), cb.to_i64()),
                (Some(ia), Some(ib)) if ((ia as u64) & mask) == ((ib as u64) & mask)
            )
        }
        _ => false,
    }
}

/// Topological order of `loop_info.body` with backedges to `header` removed.
/// Returns `None` if there is any non-header internal cycle or any non-header
/// block has a predecessor outside `loop_info.body` (irreducible entry).
fn loop_body_dag_order(cfg: &CfgAnalysis, loop_info: &NaturalLoop) -> Option<Vec<usize>> {
    let header = loop_info.header;
    for &b in &loop_info.body {
        if b != header {
            for &p_u32 in cfg.preds.row(b) {
                if !loop_info.body.contains(&(p_u32 as usize)) {
                    return None;
                }
            }
        }
    }

    let mut visited = FxHashSet::default();
    let mut active = FxHashSet::default();
    let mut postorder = Vec::with_capacity(loop_info.body.len());

    fn dfs(
        cfg: &CfgAnalysis,
        body: &FxHashSet<usize>,
        header: usize,
        b: usize,
        visited: &mut FxHashSet<usize>,
        active: &mut FxHashSet<usize>,
        postorder: &mut Vec<usize>,
    ) -> bool {
        if !active.insert(b) {
            return false;
        }
        for &s_u32 in cfg.succs.row(b) {
            let s = s_u32 as usize;
            if !body.contains(&s) || s == header {
                continue;
            }
            if active.contains(&s) {
                return false; // inner loop cycle
            }
            if !visited.contains(&s) && !dfs(cfg, body, header, s, visited, active, postorder) {
                return false;
            }
        }
        active.remove(&b);
        visited.insert(b);
        postorder.push(b);
        true
    }

    if !dfs(
        cfg,
        &loop_info.body,
        header,
        header,
        &mut visited,
        &mut active,
        &mut postorder,
    ) {
        return None;
    }
    if postorder.len() != loop_info.body.len() {
        return None;
    }
    postorder.reverse();
    Some(postorder)
}

fn eval_cond_truth(vals: &FxHashMap<u32, SymVal>, cond: &Operand) -> Option<bool> {
    match cond {
        Operand::Const(c) => Some(c.to_i64()? != 0),
        Operand::Value(v) => match vals.get(&v.0).copied() {
            Some(SymVal::Const(c, _)) => Some(c != 0),
            _ => None,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn step_lockstep_inst(
    inst: &Instruction,
    (b, header): (usize, usize),
    label_to_idx: &FxHashMap<BlockId, usize>,
    multi_def: &FxHashSet<u32>,
    active_edge: &FxHashSet<(usize, usize)>,
    vals: &mut FxHashMap<u32, SymVal>,
) -> bool {
    use crate::ir::reexports::IrConst;
    if let Instruction::InlineAsm {
        outputs,
        goto_labels,
        ..
    } = inst
    {
        if !goto_labels.is_empty() {
            // Inline asm goto may jump mid-block (including backedges)
            // before later instructions in the block execute.
            return false;
        }
        for (_, val, _) in outputs {
            vals.remove(&val.0);
        }
        return true;
    }
    if let Some(dest) = inst.dest()
        && multi_def.contains(&dest.0)
    {
        return true;
    }
    match inst {
        Instruction::Phi { .. } if b == header => {}
        Instruction::Phi { dest, ty, incoming } => {
            if !ty.is_integer() || ty.size() == 0 || ty.size() > 8 {
                return true;
            }
            let mut merged: Option<SymVal> = None;
            let mut all_match = true;
            let mut saw_active = false;
            for (op, lbl) in incoming {
                let Some(&pred_idx) = label_to_idx.get(lbl) else {
                    continue;
                };
                if !active_edge.contains(&(pred_idx, b)) {
                    continue;
                }
                saw_active = true;
                let Some(sv) = eval_operand(vals, op, *ty) else {
                    all_match = false;
                    break;
                };
                match merged {
                    None => merged = Some(sv),
                    Some(prev) if prev == sv => {}
                    Some(_) => {
                        all_match = false;
                        break;
                    }
                }
            }
            if saw_active
                && all_match
                && let Some(sv) = merged
            {
                vals.insert(dest.0, sv);
            }
        }
        Instruction::Copy { dest, src } => match src {
            Operand::Value(v) => {
                if let Some(&sv) = vals.get(&v.0) {
                    vals.insert(dest.0, sv);
                }
            }
            Operand::Const(IrConst::I8(c)) => {
                vals.insert(dest.0, SymVal::Const(*c as u8 as u64, 8));
            }
            Operand::Const(IrConst::I16(c)) => {
                vals.insert(dest.0, SymVal::Const(*c as u16 as u64, 16));
            }
            Operand::Const(IrConst::I32(c)) => {
                vals.insert(dest.0, SymVal::Const(*c as u32 as u64, 32));
            }
            Operand::Const(IrConst::I64(c)) => {
                vals.insert(dest.0, SymVal::Const(*c as u64, 64));
            }
            _ => {}
        },
        Instruction::Cast {
            dest,
            src,
            from_ty,
            to_ty,
        } if from_ty.is_integer()
            && to_ty.is_integer()
            && from_ty.size() > 0
            && from_ty.size() <= 8
            && to_ty.size() > 0
            && to_ty.size() <= 8 =>
        {
            let to_bits = (to_ty.size() * 8) as u8;
            if let Some(sv) = eval_operand(vals, src, *from_ty) {
                match sv {
                    SymVal::Const(c, from_bits) => {
                        let cast_val = if to_ty.size() > from_ty.size() && from_ty.is_signed() {
                            sext_to_i64(c, from_bits) as u64
                        } else {
                            c
                        };
                        vals.insert(
                            dest.0,
                            SymVal::Const(cast_val & mask_for_bits(to_bits), to_bits),
                        );
                    }
                    SymVal::Affine(base, from_bits, off) if from_bits == to_bits => {
                        vals.insert(dest.0, SymVal::Affine(base, to_bits, off));
                    }
                    SymVal::Affine(..) => {}
                }
            }
        }
        Instruction::BinOp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        } if ty.is_integer() && ty.size() > 0 && ty.size() <= 8 => {
            let bits = (ty.size() * 8) as u8;
            if let (Some(lv), Some(rv)) =
                (eval_operand(vals, lhs, *ty), eval_operand(vals, rhs, *ty))
                && let Some(res) = eval_binop(*op, lv, rv, bits)
            {
                vals.insert(dest.0, res);
            } else if *op == IrBinOp::And
                && (eval_operand(vals, lhs, *ty) == Some(SymVal::Const(0, bits))
                    || eval_operand(vals, rhs, *ty) == Some(SymVal::Const(0, bits)))
            {
                vals.insert(dest.0, SymVal::Const(0, bits));
            }
        }
        Instruction::Cmp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        } if ty.is_integer() && ty.size() > 0 && ty.size() <= 8 => {
            let bits = (ty.size() * 8) as u8;
            if let (Some(lv), Some(rv)) =
                (eval_operand(vals, lhs, *ty), eval_operand(vals, rhs, *ty))
                && let Some(bval) = eval_cmp(*op, lv, rv, bits)
            {
                let res_bits = inst
                    .result_type()
                    .filter(|t| t.is_integer() && t.size() > 0 && t.size() <= 8)
                    .map_or(32, |t| (t.size() * 8) as u8);
                vals.insert(dest.0, SymVal::Const(u64::from(bval), res_bits));
            }
        }
        Instruction::Select {
            dest,
            cond,
            true_val,
            false_val,
            ty,
        } if ty.is_integer() && ty.size() > 0 && ty.size() <= 8 => {
            if let Some(taken) = eval_cond_truth(vals, cond) {
                let chosen = if taken { true_val } else { false_val };
                if let Some(sv) = eval_operand(vals, chosen, *ty) {
                    vals.insert(dest.0, sv);
                }
            }
        }
        _ => {}
    }
    true
}

fn prove_lockstep_equal(
    func: &IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
    multi_def: &FxHashSet<u32>,
    loop_info: &NaturalLoop,
    dag_order: &[usize],
    latches: &[usize],
    header_phis: &[HeaderPhi],
    phi_a: &HeaderPhi,
    phi_b: &HeaderPhi,
) -> bool {
    let header = loop_info.header;
    let mut vals: FxHashMap<u32, SymVal> = FxHashMap::default();
    for p in header_phis {
        let base = if p.dest == phi_b.dest {
            phi_a.dest.0
        } else {
            p.dest.0
        };
        vals.insert(p.dest.0, SymVal::Affine(base, p.bits, 0));
    }

    let num_blocks = func.blocks.len();
    let mut active_block = vec![false; num_blocks];
    let mut active_edge: FxHashSet<(usize, usize)> = FxHashSet::default();
    active_block[header] = true;

    let mut backedge_active = vec![false; num_blocks];

    for &b in dag_order {
        if !active_block[b] {
            continue;
        }
        let block = &func.blocks[b];
        for inst in &block.instructions {
            if !step_lockstep_inst(
                inst,
                (b, header),
                label_to_idx,
                multi_def,
                &active_edge,
                &mut vals,
            ) {
                return false;
            }
        }

        let activate_succ = |target: BlockId,
                             active_block: &mut [bool],
                             active_edge: &mut FxHashSet<(usize, usize)>,
                             backedge_active: &mut [bool]| {
            let Some(&s) = label_to_idx.get(&target) else {
                return;
            };
            if s == header {
                backedge_active[b] = true;
            } else if loop_info.body.contains(&s) {
                active_block[s] = true;
                active_edge.insert((b, s));
            }
        };

        match &block.terminator {
            Terminator::Branch(lbl) => {
                activate_succ(
                    *lbl,
                    &mut active_block,
                    &mut active_edge,
                    &mut backedge_active,
                );
            }
            Terminator::CondBranch {
                cond,
                true_label,
                false_label,
            } => {
                if let Some(taken) = eval_cond_truth(&vals, cond) {
                    let lbl = if taken { *true_label } else { *false_label };
                    activate_succ(
                        lbl,
                        &mut active_block,
                        &mut active_edge,
                        &mut backedge_active,
                    );
                } else {
                    activate_succ(
                        *true_label,
                        &mut active_block,
                        &mut active_edge,
                        &mut backedge_active,
                    );
                    activate_succ(
                        *false_label,
                        &mut active_block,
                        &mut active_edge,
                        &mut backedge_active,
                    );
                }
            }
            Terminator::Switch {
                val,
                cases,
                default,
                ty,
            } => {
                let chosen = match val {
                    Operand::Const(c) => {
                        crate::passes::cfg_simplify::constant_switch_target(c, *ty, cases, *default)
                    }
                    Operand::Value(v) => {
                        let switch_bits = if ty.is_integer() && ty.size() >= 1 && ty.size() <= 8 {
                            Some((ty.size() as u8) * 8)
                        } else {
                            None
                        };
                        match (switch_bits, vals.get(&v.0).copied()) {
                            (Some(sb), Some(SymVal::Const(c, bits))) if bits == sb => {
                                let mask = mask_for_bits(bits);
                                let cv = c & mask;
                                Some(
                                    cases
                                        .iter()
                                        .find(|(k, _)| ((*k as u64) & mask) == cv)
                                        .map_or(*default, |(_, l)| *l),
                                )
                            }
                            _ => None,
                        }
                    }
                };
                if let Some(chosen) = chosen {
                    activate_succ(
                        chosen,
                        &mut active_block,
                        &mut active_edge,
                        &mut backedge_active,
                    );
                } else {
                    for (_, l) in cases {
                        activate_succ(
                            *l,
                            &mut active_block,
                            &mut active_edge,
                            &mut backedge_active,
                        );
                    }
                    activate_succ(
                        *default,
                        &mut active_block,
                        &mut active_edge,
                        &mut backedge_active,
                    );
                }
            }
            Terminator::Return(_) | Terminator::Unreachable | Terminator::Trap => {}
            Terminator::IndirectBranch { .. } => {
                // Indirect control flow may target any block in the loop;
                // fail closed rather than missing active edges.
                return false;
            }
        }
    }

    if !latches.iter().any(|&latch| backedge_active[latch]) {
        return false;
    }

    for &latch in latches {
        if !backedge_active[latch] {
            continue;
        }
        let latch_lbl = func.blocks[latch].label;
        let Some((back_a, _)) = phi_a.incoming.iter().find(|(_, l)| *l == latch_lbl) else {
            return false;
        };
        let Some((back_b, _)) = phi_b.incoming.iter().find(|(_, l)| *l == latch_lbl) else {
            return false;
        };
        let Some(va) = eval_operand(&vals, back_a, phi_a.ty) else {
            return false;
        };
        let Some(vb) = eval_operand(&vals, back_b, phi_b.ty) else {
            return false;
        };
        if va != vb {
            return false;
        }
    }
    true
}

fn phi_dominates_all_uses(
    func: &IrFunction,
    header: usize,
    phi_val: Value,
    label_to_idx: &FxHashMap<BlockId, usize>,
    dom: &DominanceChecker,
) -> bool {
    for (bi, block) in func.blocks.iter().enumerate() {
        for inst in &block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                for (op, from_lbl) in incoming {
                    if let Operand::Value(v) = op
                        && *v == phi_val
                    {
                        let Some(&pred_idx) = label_to_idx.get(from_lbl) else {
                            return false;
                        };
                        if !dom.dominates(header, pred_idx) {
                            return false;
                        }
                    }
                }
            } else {
                let mut ok = true;
                inst.for_each_used_value(|uid| {
                    if uid == phi_val.0 && !dom.dominates(header, bi) {
                        ok = false;
                    }
                });
                if !ok {
                    return false;
                }
            }
        }
        let mut ok = true;
        block.terminator.for_each_used_value(|uid| {
            if uid == phi_val.0 && !dom.dominates(header, bi) {
                ok = false;
            }
        });
        if !ok {
            return false;
        }
    }
    true
}

fn collect_header_phis(func: &IrFunction, header: usize) -> Vec<HeaderPhi> {
    let mut phis = Vec::new();
    for (ii, inst) in func.blocks[header].instructions.iter().enumerate() {
        let Instruction::Phi { dest, ty, incoming } = inst else {
            break;
        };
        if ty.is_integer() && ty.size() > 0 && ty.size() <= 8 {
            phis.push(HeaderPhi {
                inst_idx: ii,
                dest: *dest,
                ty: *ty,
                bits: (ty.size() * 8) as u8,
                incoming: incoming.clone(),
            });
        }
    }
    phis
}

pub(crate) fn run_function(func: &mut IrFunction) -> usize {
    if func.blocks.len() < 2 {
        return 0;
    }
    let mut total_replaced = 0usize;

    for _ in 0..8 {
        let cfg = CfgAnalysis::build(func);
        let dom = DominanceChecker::new(cfg.num_blocks, &cfg.idom);
        let label_to_idx = build_label_map(func);
        let multi_def = find_multi_def_values(func);
        let loops = find_natural_loops(cfg.num_blocks, &cfg.preds, &cfg.succs, &cfg.idom);
        if loops.is_empty() {
            break;
        }

        let mut copy_src: FxHashMap<u32, Operand> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Copy { dest, src } = inst
                    && !multi_def.contains(&dest.0)
                    && !matches!(src, Operand::Value(sv) if multi_def.contains(&sv.0))
                {
                    copy_src.insert(dest.0, *src);
                }
            }
        }

        let mut exact_match: Option<(usize, usize, Value, Value)> = None;
        let mut cast_match: Option<(usize, usize, Value, IrType, Value, IrType)> = None;

        'loop_search: for loop_info in &loops {
            if loop_info.body.len() > 32 {
                continue;
            }
            let header = loop_info.header;
            let mut preheaders = Vec::new();
            let mut latches = Vec::new();
            for &p_u32 in cfg.preds.row(header) {
                let p = p_u32 as usize;
                if loop_info.body.contains(&p) {
                    latches.push(p);
                } else {
                    preheaders.push(p);
                }
            }
            if preheaders.is_empty() || latches.is_empty() {
                continue;
            }
            let header_phis = collect_header_phis(func, header);
            if header_phis.len() < 2 {
                continue;
            }
            let Some(dag_order) = loop_body_dag_order(&cfg, loop_info) else {
                continue;
            };

            for i in 0..header_phis.len() {
                let pa = &header_phis[i];
                if multi_def.contains(&pa.dest.0) {
                    continue;
                }
                for pb in &header_phis[(i + 1)..] {
                    if pa.bits != pb.bits || multi_def.contains(&pb.dest.0) {
                        continue;
                    }
                    if pa.ty != pb.ty && cast_match.is_some() {
                        continue;
                    }
                    let init_equal = preheaders.iter().all(|&pre| {
                        let pre_lbl = func.blocks[pre].label;
                        let oa = pa.incoming.iter().find(|(_, l)| *l == pre_lbl);
                        let ob = pb.incoming.iter().find(|(_, l)| *l == pre_lbl);
                        matches!(
                            (oa, ob),
                            (Some((va, _)), Some((vb, _))) if operands_same(va, vb, pa.bits, &copy_src)
                        )
                    });
                    if !init_equal {
                        continue;
                    }
                    if !phi_dominates_all_uses(func, header, pb.dest, &label_to_idx, &dom) {
                        continue;
                    }
                    if prove_lockstep_equal(
                        func,
                        &label_to_idx,
                        &multi_def,
                        loop_info,
                        &dag_order,
                        &latches,
                        &header_phis,
                        pa,
                        pb,
                    ) {
                        if pa.ty == pb.ty {
                            exact_match = Some((header, pb.inst_idx, pa.dest, pb.dest));
                            break 'loop_search;
                        } else {
                            cast_match =
                                Some((header, pb.inst_idx, pa.dest, pa.ty, pb.dest, pb.ty));
                        }
                    }
                }
            }
        }

        if let Some((header, remove_idx, keep_val, drop_val)) = exact_match {
            let mut map = FxHashMap::default();
            map.insert(drop_val.0, keep_val.0);
            for block in &mut func.blocks {
                for inst in &mut block.instructions {
                    replace_values_in_inst_map(inst, &map);
                }
                replace_values_in_terminator_map(&mut block.terminator, &map);
            }
            let hb = &mut func.blocks[header];
            hb.instructions.remove(remove_idx);
            if remove_idx < hb.source_spans.len() {
                hb.source_spans.remove(remove_idx);
            }
            if remove_idx < hb.source_inline_ids.len() {
                hb.source_inline_ids.remove(remove_idx);
            }
            total_replaced += 1;
        } else if let Some((header, remove_idx, keep_val, keep_ty, drop_val, drop_ty)) = cast_match
        {
            // Keep `drop_val`'s exact IR type for downstream passes (`Phi`/use
            // typing) by replacing its Phi with a same-width `Cast` right after
            // the remaining header Phis.
            let hb = &mut func.blocks[header];
            hb.instructions.remove(remove_idx);
            let span =
                (remove_idx < hb.source_spans.len()).then(|| hb.source_spans.remove(remove_idx));
            let inline_id = (remove_idx < hb.source_inline_ids.len())
                .then(|| hb.source_inline_ids.remove(remove_idx));
            let phi_end = hb
                .instructions
                .iter()
                .take_while(|i| matches!(i, Instruction::Phi { .. }))
                .count();
            hb.instructions.insert(
                phi_end,
                Instruction::Cast {
                    dest: drop_val,
                    src: Operand::Value(keep_val),
                    from_ty: keep_ty,
                    to_ty: drop_ty,
                },
            );
            if let Some(s) = span
                && phi_end <= hb.source_spans.len()
            {
                hb.source_spans.insert(phi_end, s);
            }
            if let Some(id) = inline_id
                && phi_end <= hb.source_inline_ids.len()
            {
                hb.source_inline_ids.insert(phi_end, id);
            }
            total_replaced += 1;
        } else {
            break;
        }
    }

    total_replaced
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::source::Span;
    use crate::ir::instruction::BasicBlock;
    use crate::ir::reexports::IrConst;

    #[test]
    fn equates_ring_fifo_lockstep_head_and_tail_phis() {
        let entry = BlockId(0);
        let header = BlockId(1);
        let body = BlockId(2);
        let if1_then = BlockId(3);
        let if1_join = BlockId(4);
        let if2_then = BlockId(5);
        let latch = BlockId(6);
        let exit = BlockId(7);

        let mut func = IrFunction::new("fifo".into(), IrType::U32, vec![], false);
        func.next_value_id = 30;
        let iv = Value(0);
        let head = Value(1);
        let tail = Value(2);
        let iv_next = Value(3);
        let cmp_loop = Value(4);
        let diff = Value(5);
        let masked = Value(6);
        let c1 = Value(7);
        let head1 = Value(8);
        let head_after = Value(9);
        let c2 = Value(10);
        let tail1 = Value(11);
        let tail_next = Value(12);
        let sum_diff = Value(13);

        let mk = |label, instructions, terminator| BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: vec![],
        };

        func.blocks = vec![
            mk(entry, vec![], Terminator::Branch(header)),
            mk(
                header,
                vec![
                    Instruction::Phi {
                        dest: iv,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(iv_next), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: head,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(head_after), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: tail,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(tail_next), latch),
                        ],
                    },
                    Instruction::Cmp {
                        dest: cmp_loop,
                        op: IrCmpOp::Slt,
                        lhs: Operand::Value(iv),
                        rhs: Operand::Const(IrConst::I32(100)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(cmp_loop),
                    true_label: body,
                    false_label: exit,
                },
            ),
            mk(
                body,
                vec![
                    Instruction::BinOp {
                        dest: diff,
                        op: IrBinOp::Sub,
                        lhs: Operand::Value(head),
                        rhs: Operand::Value(tail),
                        ty: IrType::U32,
                    },
                    Instruction::BinOp {
                        dest: masked,
                        op: IrBinOp::And,
                        lhs: Operand::Value(diff),
                        rhs: Operand::Const(IrConst::I32(1023)),
                        ty: IrType::U32,
                    },
                    Instruction::Cmp {
                        dest: c1,
                        op: IrCmpOp::Ne,
                        lhs: Operand::Value(masked),
                        rhs: Operand::Const(IrConst::I32(1023)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(c1),
                    true_label: if1_then,
                    false_label: if1_join,
                },
            ),
            mk(
                if1_then,
                vec![Instruction::BinOp {
                    dest: head1,
                    op: IrBinOp::Add,
                    lhs: Operand::Value(head),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::U32,
                }],
                Terminator::Branch(if1_join),
            ),
            mk(
                if1_join,
                vec![
                    Instruction::Phi {
                        dest: head_after,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Value(head), body),
                            (Operand::Value(head1), if1_then),
                        ],
                    },
                    Instruction::Cmp {
                        dest: c2,
                        op: IrCmpOp::Ne,
                        lhs: Operand::Value(head_after),
                        rhs: Operand::Value(tail),
                        ty: IrType::U32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(c2),
                    true_label: if2_then,
                    false_label: latch,
                },
            ),
            mk(
                if2_then,
                vec![Instruction::BinOp {
                    dest: tail1,
                    op: IrBinOp::Add,
                    lhs: Operand::Value(tail),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::U32,
                }],
                Terminator::Branch(latch),
            ),
            mk(
                latch,
                vec![
                    Instruction::Phi {
                        dest: tail_next,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Value(tail), if1_join),
                            (Operand::Value(tail1), if2_then),
                        ],
                    },
                    Instruction::BinOp {
                        dest: iv_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(iv),
                        rhs: Operand::Const(IrConst::I32(1)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::Branch(header),
            ),
            mk(
                exit,
                vec![Instruction::BinOp {
                    dest: sum_diff,
                    op: IrBinOp::Add,
                    lhs: Operand::Value(head),
                    rhs: Operand::Value(tail),
                    ty: IrType::U32,
                }],
                Terminator::Return(Some(Operand::Value(sum_diff))),
            ),
        ];
        for b in &mut func.blocks {
            b.source_spans = vec![Span::dummy(); b.instructions.len()];
        }

        let replaced = run_function(&mut func);
        assert_eq!(replaced, 2);
        assert_eq!(
            func.blocks[1]
                .instructions
                .iter()
                .filter(|i| matches!(i, Instruction::Phi { .. }))
                .count(),
            1
        );
        assert_eq!(
            func.blocks[1].source_spans.len(),
            func.blocks[1].instructions.len()
        );
        assert!(matches!(
            func.blocks[1].instructions.get(1),
            Some(Instruction::Cast {
                dest,
                src: Operand::Value(src),
                from_ty: IrType::I32,
                to_ty: IrType::U32,
            }) if *dest == head && *src == iv
        ));
    }

    #[test]
    fn refuses_divergent_backedge_steps() {
        let entry = BlockId(0);
        let header = BlockId(1);
        let latch = BlockId(2);
        let exit = BlockId(3);

        let mut func = IrFunction::new("div".into(), IrType::U32, vec![], false);
        func.next_value_id = 10;
        let a = Value(0);
        let b = Value(1);
        let a_next = Value(2);
        let b_next = Value(3);
        let cmp = Value(4);
        let mk = |label, instructions, terminator| BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: vec![],
        };
        func.blocks = vec![
            mk(entry, vec![], Terminator::Branch(header)),
            mk(
                header,
                vec![
                    Instruction::Phi {
                        dest: a,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(a_next), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: b,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(b_next), latch),
                        ],
                    },
                    Instruction::Cmp {
                        dest: cmp,
                        op: IrCmpOp::Ult,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(10)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(cmp),
                    true_label: latch,
                    false_label: exit,
                },
            ),
            mk(
                latch,
                vec![
                    Instruction::BinOp {
                        dest: a_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(1)),
                        ty: IrType::U32,
                    },
                    Instruction::BinOp {
                        dest: b_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(b),
                        rhs: Operand::Const(IrConst::I32(2)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::Branch(header),
            ),
            mk(exit, vec![], Terminator::Return(Some(Operand::Value(b)))),
        ];

        assert_eq!(run_function(&mut func), 0);
    }

    #[test]
    fn refuses_mixed_width_lockstep_phis() {
        let entry = BlockId(0);
        let header = BlockId(1);
        let latch = BlockId(2);
        let exit = BlockId(3);

        let mut func = IrFunction::new("mixed_width".into(), IrType::U64, vec![], false);
        func.next_value_id = 10;
        let a = Value(0);
        let b = Value(1);
        let a_next = Value(2);
        let b_next = Value(3);
        let cmp = Value(4);
        let mk = |label, instructions, terminator| BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: vec![],
        };
        func.blocks = vec![
            mk(entry, vec![], Terminator::Branch(header)),
            mk(
                header,
                vec![
                    Instruction::Phi {
                        dest: a,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(a_next), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: b,
                        ty: IrType::U64,
                        incoming: vec![
                            (Operand::Const(IrConst::I64(0)), entry),
                            (Operand::Value(b_next), latch),
                        ],
                    },
                    Instruction::Cmp {
                        dest: cmp,
                        op: IrCmpOp::Ult,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(10)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(cmp),
                    true_label: latch,
                    false_label: exit,
                },
            ),
            mk(
                latch,
                vec![
                    Instruction::BinOp {
                        dest: a_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(1)),
                        ty: IrType::U32,
                    },
                    Instruction::BinOp {
                        dest: b_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(b),
                        rhs: Operand::Const(IrConst::I64(1)),
                        ty: IrType::U64,
                    },
                ],
                Terminator::Branch(header),
            ),
            mk(exit, vec![], Terminator::Return(Some(Operand::Value(b)))),
        ];

        assert_eq!(run_function(&mut func), 0);
    }

    #[test]
    fn switch_u32_high_bit_matches_unsigned_case() {
        let entry = BlockId(0);
        let header = BlockId(1);
        let sw_blk = BlockId(2);
        let case_blk = BlockId(3);
        let default_blk = BlockId(4);
        let latch = BlockId(5);
        let exit = BlockId(6);

        let mut func = IrFunction::new("switch_u32_msb".into(), IrType::I32, vec![], false);
        func.next_value_id = 16;
        let a = Value(0);
        let b = Value(1);
        let i = Value(2);
        let cmp = Value(3);
        let x = Value(4);
        let x_add = Value(5);
        let x_mask = Value(6);
        let a_case = Value(7);
        let b_case = Value(8);
        let a_def = Value(9);
        let b_def = Value(10);
        let a_next = Value(11);
        let b_next = Value(12);
        let i_next = Value(13);

        let mk = |label, instructions, terminator| BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: vec![],
        };
        // In each iteration x = 0x8000_0000u32 (represented in IrConst::I64 as
        // 0x8000_0000u32 as i64). Switch case key is also 0x8000_0000u32 as i64
        // (unsigned-extended). `case_blk` diverges `a` and `b`, `default_blk`
        // keeps them equal. Lockstep must NOT conclude a == b.
        func.blocks = vec![
            mk(entry, vec![], Terminator::Branch(header)),
            mk(
                header,
                vec![
                    Instruction::Phi {
                        dest: a,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(a_next), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: b,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(b_next), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: i,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Const(IrConst::I32(0)), entry),
                            (Operand::Value(i_next), latch),
                        ],
                    },
                    Instruction::Cmp {
                        dest: cmp,
                        op: IrCmpOp::Slt,
                        lhs: Operand::Value(i),
                        rhs: Operand::Const(IrConst::I32(4)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(cmp),
                    true_label: sw_blk,
                    false_label: exit,
                },
            ),
            mk(
                sw_blk,
                vec![
                    Instruction::BinOp {
                        dest: x,
                        op: IrBinOp::Shl,
                        lhs: Operand::Const(IrConst::I32(1)),
                        rhs: Operand::Const(IrConst::I32(31)),
                        ty: IrType::U32,
                    },
                    Instruction::BinOp {
                        dest: x_add,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(x),
                        rhs: Operand::Const(IrConst::I32(0)),
                        ty: IrType::U32,
                    },
                    Instruction::BinOp {
                        dest: x_mask,
                        op: IrBinOp::And,
                        lhs: Operand::Value(x_add),
                        rhs: Operand::Const(IrConst::I32(-1)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::Switch {
                    val: Operand::Value(x_mask),
                    cases: vec![(0x8000_0000u32 as i64, case_blk)],
                    default: default_blk,
                    ty: IrType::U32,
                },
            ),
            mk(
                case_blk,
                vec![
                    Instruction::BinOp {
                        dest: a_case,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(5)),
                        ty: IrType::I32,
                    },
                    Instruction::BinOp {
                        dest: b_case,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(b),
                        rhs: Operand::Const(IrConst::I32(7)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::Branch(latch),
            ),
            mk(
                default_blk,
                vec![
                    Instruction::BinOp {
                        dest: a_def,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(3)),
                        ty: IrType::I32,
                    },
                    Instruction::BinOp {
                        dest: b_def,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(b),
                        rhs: Operand::Const(IrConst::I32(3)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::Branch(latch),
            ),
            mk(
                latch,
                vec![
                    Instruction::Phi {
                        dest: a_next,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Value(a_case), case_blk),
                            (Operand::Value(a_def), default_blk),
                        ],
                    },
                    Instruction::Phi {
                        dest: b_next,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Value(b_case), case_blk),
                            (Operand::Value(b_def), default_blk),
                        ],
                    },
                    Instruction::BinOp {
                        dest: i_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(i),
                        rhs: Operand::Const(IrConst::I32(1)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::Branch(header),
            ),
            mk(exit, vec![], Terminator::Return(Some(Operand::Value(b)))),
        ];

        assert_eq!(run_function(&mut func), 0);
    }

    #[test]
    fn refuses_copy_of_multi_def_source() {
        let entry = BlockId(0);
        let pre2 = BlockId(1);
        let header = BlockId(2);
        let latch = BlockId(3);
        let exit = BlockId(4);

        let mut func = IrFunction::new("multi_def_copy".into(), IrType::I32, vec![], false);
        func.next_value_id = 12;
        let m = Value(0);
        let c1 = Value(1);
        let c2 = Value(2);
        let a = Value(3);
        let b = Value(4);
        let cmp = Value(5);
        let a_next = Value(6);
        let b_next = Value(7);

        let mk = |label, instructions, terminator| BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: vec![],
        };
        func.blocks = vec![
            mk(
                entry,
                vec![
                    Instruction::Copy {
                        dest: m,
                        src: Operand::Const(IrConst::I32(0)),
                    },
                    Instruction::Copy {
                        dest: c1,
                        src: Operand::Value(m),
                    },
                ],
                Terminator::Branch(pre2),
            ),
            mk(
                pre2,
                vec![
                    Instruction::Copy {
                        dest: m,
                        src: Operand::Const(IrConst::I32(1)),
                    },
                    Instruction::Copy {
                        dest: c2,
                        src: Operand::Value(m),
                    },
                ],
                Terminator::Branch(header),
            ),
            mk(
                header,
                vec![
                    Instruction::Phi {
                        dest: a,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Value(c1), entry), // bogus label shape? use single preheader pre2!
                            (Operand::Value(a_next), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: b,
                        ty: IrType::I32,
                        incoming: vec![
                            (Operand::Value(c2), entry),
                            (Operand::Value(b_next), latch),
                        ],
                    },
                    Instruction::Cmp {
                        dest: cmp,
                        op: IrCmpOp::Slt,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(10)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(cmp),
                    true_label: latch,
                    false_label: exit,
                },
            ),
            mk(
                latch,
                vec![
                    Instruction::BinOp {
                        dest: a_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I32(1)),
                        ty: IrType::I32,
                    },
                    Instruction::BinOp {
                        dest: b_next,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(b),
                        rhs: Operand::Const(IrConst::I32(1)),
                        ty: IrType::I32,
                    },
                ],
                Terminator::Branch(header),
            ),
            mk(exit, vec![], Terminator::Return(Some(Operand::Value(b)))),
        ];
        // Fix incoming pred label to pre2 so preheader matching works cleanly.
        for inst in &mut func.blocks[2].instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                incoming[0].1 = pre2;
            }
        }

        assert_eq!(run_function(&mut func), 0);
    }

    #[test]
    fn refuses_lockstep_when_switch_high_bit_case_diverges() {
        // Switch on U32 where `a` holds 0x8000_0000: frontend lowers `case 0x80000000u:`
        // as `v as i64` (`0x0000_0000_8000_0000`), while `sext_to_i64` yielded `-2147483648`
        // and silently routed to `default`! Lockstep must follow the matching U32 case and
        // refuse equating `a` and `b` when that arm diverges.
        let mut func = IrFunction::new("sw_u32".to_string(), IrType::U32, vec![], false);
        let (entry, header, body, c_hi, c_def, latch, exit) = (
            BlockId(0),
            BlockId(1),
            BlockId(2),
            BlockId(3),
            BlockId(4),
            BlockId(5),
            BlockId(6),
        );
        let (a, b, a_hi, b_hi, a_def, b_def, a_join, b_join, a_next, b_next, cond) = (
            Value(0),
            Value(1),
            Value(2),
            Value(3),
            Value(4),
            Value(5),
            Value(6),
            Value(7),
            Value(8),
            Value(9),
            Value(10),
        );
        func.next_value_id = 11;
        let mk = |label, instructions, terminator| BasicBlock {
            label,
            instructions,
            terminator,
            source_spans: vec![],
            source_inline_ids: vec![],
        };
        func.blocks = vec![
            mk(entry, vec![], Terminator::Branch(header)),
            mk(
                header,
                vec![
                    Instruction::Phi {
                        dest: a,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Const(IrConst::I64(0x8000_0000)), entry),
                            (Operand::Value(a_next), latch),
                        ],
                    },
                    Instruction::Phi {
                        dest: b,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Const(IrConst::I64(0x8000_0000)), entry),
                            (Operand::Value(b_next), latch),
                        ],
                    },
                    Instruction::Cmp {
                        dest: cond,
                        op: IrCmpOp::Ugt,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I64(0x7fff_ffff)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(cond),
                    true_label: body,
                    false_label: exit,
                },
            ),
            mk(
                body,
                vec![],
                Terminator::Switch {
                    val: Operand::Value(a),
                    cases: vec![(0x8000_0000u32 as i64, c_hi), (0, c_def)],
                    default: c_def,
                    ty: IrType::U32,
                },
            ),
            mk(
                c_hi,
                vec![
                    Instruction::BinOp {
                        dest: a_hi,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I64(5)),
                        ty: IrType::U32,
                    },
                    Instruction::BinOp {
                        dest: b_hi,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(b),
                        rhs: Operand::Const(IrConst::I64(7)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::Branch(latch),
            ),
            mk(
                c_def,
                vec![
                    Instruction::BinOp {
                        dest: a_def,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(a),
                        rhs: Operand::Const(IrConst::I64(3)),
                        ty: IrType::U32,
                    },
                    Instruction::BinOp {
                        dest: b_def,
                        op: IrBinOp::Add,
                        lhs: Operand::Value(b),
                        rhs: Operand::Const(IrConst::I64(3)),
                        ty: IrType::U32,
                    },
                ],
                Terminator::Branch(latch),
            ),
            mk(
                latch,
                vec![
                    Instruction::Phi {
                        dest: a_join,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Value(a_hi), c_hi),
                            (Operand::Value(a_def), c_def),
                        ],
                    },
                    Instruction::Phi {
                        dest: b_join,
                        ty: IrType::U32,
                        incoming: vec![
                            (Operand::Value(b_hi), c_hi),
                            (Operand::Value(b_def), c_def),
                        ],
                    },
                    Instruction::Copy {
                        dest: a_next,
                        src: Operand::Value(a_join),
                    },
                    Instruction::Copy {
                        dest: b_next,
                        src: Operand::Value(b_join),
                    },
                ],
                Terminator::Branch(header),
            ),
            mk(exit, vec![], Terminator::Return(Some(Operand::Value(b)))),
        ];

        assert_eq!(run_function(&mut func), 0);
    }
}
