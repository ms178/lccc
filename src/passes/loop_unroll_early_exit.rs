//! Bounded early-exit counted loop partial unrolling.
//!
//! Targets small, read-only bottom-tested (`do { ... if (cond) exit; ... }
//! while (iv < limit)`) loops whose constant trip count `trip` is an exact
//! multiple of the unroll factor `k ∈ {2, 4, 8}` (e.g. bounded byte-compare
//! and match-extension loops such as `zlib_compare256_64`).
//!
//! Legality:
//! - Exact constant `do-while` trip count with overflow-checked `init + step`
//!   and `trip % k == 0`, so all `k` unrolled steps are strictly within the
//!   original loop bound (zero out-of-bounds speculation).
//! - Sequential early-exit gating: step `j` runs only after step `j - 1`
//!   passed its early-exit guard (zero speculation past a mismatch or guard
//!   page).
//! - Read-only, clone-safe body: at least one non-volatile load; no stores,
//!   calls, atomics, volatile loads, `Memcpy`, inline assembly, or SIMD
//!   intrinsics.
//! - Exact SSA repair: dominance of every live-out use is verified before any
//!   IR mutation; live-out values from `header` merge through explicit phis in
//!   `early_exit`.
//!
//! Pass-pipeline kill switch: `CCC_DISABLE_PASSES=early_exit_unroll`.

use super::*;
use crate::common::source::Span;

thread_local! {
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(crate) fn set_enabled(value: bool) {
    ENABLED.with(|v| v.set(value));
}

#[inline]
fn is_enabled() -> bool {
    ENABLED.with(|v| v.get())
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Config {
    pub max_factor: usize,
    pub compact_return: bool,
    pub require_compact_return: bool,
}

struct EarlyExitPlan {
    compact_return: bool,
    header: usize,
    latch: usize,
    early_exit_bi: usize,
    normal_exit_bi: usize,
    header_true_is_latch: bool,
    phis: Vec<HeaderPhi>,
    first_non_phi: usize,
    latch_step_indices: Vec<usize>,
    k: usize,
    early_phi_needed: Vec<(u32, IrType)>,
    early_rename_blocks: Vec<usize>,
    normal_rename_blocks: Vec<usize>,
}

/// Entry point called once per eligible 2-block loop during `UnrollPhase::PostVec`.
pub(super) fn try_unroll(
    func: &mut IrFunction,
    lp: &loop_analysis::NaturalLoop,
    cfg: &CfgAnalysis,
    config: Config,
) -> bool {
    if !is_enabled() {
        return false;
    }
    let Some(plan) = analyze(func, lp, cfg, config) else {
        return false;
    };
    apply(func, plan);
    true
}

/// Compute exact constant trip count for a bottom-tested `do-while` loop
/// (`iv` starts at `iv_init`, advances by `iv_step` before the latch compare
/// `continue_cmp(iv_next, limit)`). Rejects any wrap on `iv_init + iv_step`.
fn do_while_trip(
    iv_init: i64,
    limit: i64,
    continue_cmp: IrCmpOp,
    iv_step: i64,
    iv_ty: IrType,
) -> Option<i64> {
    if iv_step == 0 || !matches!(iv_ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64) {
        return None;
    }
    let init_norm = normalize_to_type(iv_init, iv_ty)?;
    let (lo, hi, init_d): (i128, i128, i128) = match iv_ty {
        IrType::I32 => (i32::MIN as i128, i32::MAX as i128, init_norm as i128),
        IrType::U32 => (0, u32::MAX as i128, (init_norm as u64) as i128),
        IrType::I64 => (i64::MIN as i128, i64::MAX as i128, init_norm as i128),
        IrType::U64 => (0, u64::MAX as i128, (init_norm as u64) as i128),
        _ => return None,
    };
    let next_d = init_d.checked_add(iv_step as i128)?;
    if next_d < lo || next_d > hi {
        return None;
    }
    let next_i64 = if iv_ty.is_unsigned() {
        (next_d as u64) as i64
    } else {
        next_d as i64
    };
    let rem = complete_unroll_trip(next_i64, limit, continue_cmp, iv_step, iv_ty)?;
    rem.checked_add(1)
}

/// Inspect `latch`'s `CondBranch` condition to recover `(iv_phi, iv_ty, step,
/// continue_cmp, limit, cmp_chain_indices)`.
fn find_latch_counted_exit(
    func: &IrFunction,
    header: usize,
    latch: usize,
    latch_label: BlockId,
    phis: &[HeaderPhi],
) -> Option<(Value, IrType, i64, IrCmpOp, Operand, FxHashSet<usize>)> {
    let header_label = func.blocks[header].label;
    let Terminator::CondBranch {
        cond: Operand::Value(cond_v),
        true_label,
        false_label,
    } = &func.blocks[latch].terminator
    else {
        return None;
    };
    let mut cond_v = *cond_v;
    let cont_on_true = if *true_label == header_label {
        true
    } else if *false_label == header_label {
        false
    } else {
        return None;
    };

    let latch_insts = &func.blocks[latch].instructions;
    let mut cmp_chain: FxHashSet<usize> = FxHashSet::default();
    let mut cmp_idx: Option<usize> = None;
    for _ in 0..4 {
        let idx = latch_insts.iter().rposition(|i| i.dest() == Some(cond_v))?;
        match &latch_insts[idx] {
            Instruction::Cmp { .. } => {
                cmp_chain.insert(idx);
                cmp_idx = Some(idx);
                break;
            }
            Instruction::Cast {
                src: Operand::Value(s),
                ..
            }
            | Instruction::Copy {
                src: Operand::Value(s),
                ..
            } => {
                cmp_chain.insert(idx);
                cond_v = *s;
            }
            _ => return None,
        }
    }
    let cmp_idx = cmp_idx?;
    let Instruction::Cmp {
        op: raw_op,
        lhs,
        rhs,
        ty: cmp_ty,
        ..
    } = &latch_insts[cmp_idx]
    else {
        return None;
    };
    if !matches!(
        cmp_ty,
        IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64
    ) {
        return None;
    }

    // Match either side against a header phi updated in `latch` by `Add/Sub(phi, const)`.
    let match_side = |side: &Operand| -> Option<(Value, IrType, i64)> {
        let Operand::Value(v) = side else {
            return None;
        };
        let phi = phis
            .iter()
            .find(|p| p.ty == *cmp_ty && p.back == Operand::Value(*v))?;
        let def = latch_insts.iter().find(|i| i.dest() == Some(*v))?;
        let Instruction::BinOp {
            op,
            lhs: bl,
            rhs: br,
            ty: bty,
            ..
        } = def
        else {
            return None;
        };
        if *bty != *cmp_ty {
            return None;
        }
        let step = match op {
            IrBinOp::Add => {
                if *bl == Operand::Value(Value(phi.id)) {
                    resolve_const_operand(func, br, 0)?
                } else if *br == Operand::Value(Value(phi.id)) {
                    resolve_const_operand(func, bl, 0)?
                } else {
                    return None;
                }
            }
            IrBinOp::Sub => {
                if *bl == Operand::Value(Value(phi.id)) {
                    resolve_const_operand(func, br, 0)?.checked_neg()?
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        (step != 0).then_some((Value(phi.id), *cmp_ty, step))
    };

    let (iv_phi, iv_ty, step, limit, iv_is_lhs) = if let Some((p, ty, s)) = match_side(lhs) {
        (p, ty, s, rhs.clone(), true)
    } else if let Some((p, ty, s)) = match_side(rhs) {
        (p, ty, s, lhs.clone(), false)
    } else {
        return None;
    };

    // Only omit cmp_chain from intermediate copies if its values are used
    // exclusively inside cmp_chain / latch's CondBranch.
    let chain_vals: FxHashSet<u32> = cmp_chain
        .iter()
        .filter_map(|&idx| latch_insts[idx].dest().map(|d| d.0))
        .collect();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, inst) in block.instructions.iter().enumerate() {
            if bi == latch && cmp_chain.contains(&ii) {
                continue;
            }
            let mut leaked = false;
            crate::backend::liveness::for_each_operand_in_instruction(inst, |o| {
                if let Operand::Value(v) = o
                    && chain_vals.contains(&v.0)
                {
                    leaked = true;
                }
            });
            crate::backend::liveness::for_each_value_use_in_instruction(inst, |v| {
                if chain_vals.contains(&v.0) {
                    leaked = true;
                }
            });
            if leaked {
                return None;
            }
        }
        if bi != latch {
            let mut leaked = false;
            crate::backend::liveness::for_each_operand_in_terminator(&block.terminator, |o| {
                if let Operand::Value(v) = o
                    && chain_vals.contains(&v.0)
                {
                    leaked = true;
                }
            });
            if leaked {
                return None;
            }
        }
    }

    let _ = latch_label;
    let cont_cmp = canonical_continue_cmp(*raw_op, iv_is_lhs, !cont_on_true);
    Some((iv_phi, iv_ty, step, cont_cmp, limit, cmp_chain))
}

fn inst_is_readonly_clone_safe(inst: &Instruction) -> bool {
    match inst {
        Instruction::Load {
            volatile: false, ..
        }
        | Instruction::BinOp { .. }
        | Instruction::UnaryOp { .. }
        | Instruction::Cmp { .. }
        | Instruction::GetElementPtr { .. }
        | Instruction::Cast { .. }
        | Instruction::Copy { .. }
        | Instruction::Select { .. }
        | Instruction::GlobalAddr { .. }
        | Instruction::LabelAddr { .. } => true,
        Instruction::Intrinsic { op, .. } => op.is_pure() && !op.produces_vector_value(),
        _ => false,
    }
}

fn inst_value_type(inst: &Instruction, phis: &[HeaderPhi]) -> Option<IrType> {
    if let Instruction::Phi { dest, .. } = inst {
        return phis.iter().find(|p| p.id == dest.0).map(|p| p.ty);
    }
    inst.result_type()
}

fn analyze(
    func: &IrFunction,
    lp: &loop_analysis::NaturalLoop,
    cfg: &CfgAnalysis,
    config: Config,
) -> Option<EarlyExitPlan> {
    if lp.body.len() != 2 {
        return None;
    }
    let header = lp.header;
    let back_preds: Vec<usize> = cfg
        .preds
        .row(header)
        .iter()
        .map(|&p| p as usize)
        .filter(|p| lp.body.contains(p))
        .collect();
    if back_preds.len() != 1 {
        return None;
    }
    let latch = back_preds[0];
    if latch == header {
        return None;
    }
    let _preheader = loop_analysis::find_preheader(header, &lp.body, &cfg.preds)?;
    if cfg.preds.row(latch).len() != 1 || cfg.preds.row(latch)[0] as usize != header {
        return None;
    }
    if func.blocks[latch]
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Phi { .. }))
    {
        return None;
    }

    let header_label = func.blocks[header].label;
    let latch_label = func.blocks[latch].label;

    let (early_exit_label, header_true_is_latch) = match &func.blocks[header].terminator {
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } if *true_label == latch_label && *false_label != header_label => (*false_label, true),
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } if *false_label == latch_label && *true_label != header_label => (*true_label, false),
        _ => return None,
    };
    let normal_exit_label = match &func.blocks[latch].terminator {
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } if *true_label == header_label && *false_label != latch_label => *false_label,
        Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } if *false_label == header_label && *true_label != latch_label => *true_label,
        _ => return None,
    };
    if early_exit_label == normal_exit_label {
        return None;
    }
    let early_exit_bi = func
        .blocks
        .iter()
        .position(|b| b.label == early_exit_label)?;
    let normal_exit_bi = func
        .blocks
        .iter()
        .position(|b| b.label == normal_exit_label)?;
    if lp.body.contains(&early_exit_bi) || lp.body.contains(&normal_exit_bi) {
        return None;
    }

    let phis = collect_header_phis(func, header, latch_label)?;
    if phis.is_empty() || phis.len() > 8 {
        return None;
    }
    let first_non_phi = func.blocks[header]
        .instructions
        .iter()
        .position(|i| !matches!(i, Instruction::Phi { .. }))?;
    if func.blocks[header].instructions[first_non_phi..]
        .iter()
        .any(|i| matches!(i, Instruction::Phi { .. }))
    {
        return None;
    }

    let (iv_phi, iv_ty, iv_step, cont_cmp, limit_op, cmp_chain) =
        find_latch_counted_exit(func, header, latch, latch_label, &phis)?;
    let iv_init_op = &phis.iter().find(|p| p.id == iv_phi.0)?.init;
    let iv_init = resolve_const_operand(func, iv_init_op, 0)?;
    let limit = resolve_const_operand(func, &limit_op, 0)?;
    let trip = do_while_trip(iv_init, limit, cont_cmp, iv_step, iv_ty)?;

    let header_work = &func.blocks[header].instructions[first_non_phi..];
    if !header_work.iter().any(|i| {
        matches!(
            i,
            Instruction::Load {
                volatile: false,
                ..
            }
        )
    }) {
        return None;
    }
    if !header_work.iter().all(inst_is_readonly_clone_safe) {
        return None;
    }
    let mut latch_step_indices = Vec::new();
    for (ii, inst) in func.blocks[latch].instructions.iter().enumerate() {
        if !inst_is_readonly_clone_safe(inst) {
            return None;
        }
        if !cmp_chain.contains(&ii) {
            latch_step_indices.push(ii);
        }
    }

    let step_work = header_work.len() + latch_step_indices.len();
    let k = if config.max_factor >= 8 && step_work <= 10 && trip >= 16 && trip % 8 == 0 {
        8
    } else if config.max_factor >= 4 && step_work <= 16 && trip >= 8 && trip % 4 == 0 {
        4
    } else if config.max_factor >= 2 && step_work <= 24 && trip >= 4 && trip % 2 == 0 {
        2
    } else {
        return None;
    };
    if step_work.saturating_mul(k) > 96 {
        return None;
    }

    // Verify dominance of every live-out use of header/latch definitions.
    let mut header_def_ty: FxHashMap<u32, IrType> = FxHashMap::default();
    let mut header_defs: FxHashSet<u32> = FxHashSet::default();
    for inst in &func.blocks[header].instructions {
        if let Some(d) = inst.dest() {
            header_defs.insert(d.0);
            if let Some(ty) = inst_value_type(inst, &phis) {
                header_def_ty.insert(d.0, ty);
            }
        }
    }
    let latch_defs: FxHashSet<u32> = func.blocks[latch]
        .instructions
        .iter()
        .filter_map(|i| i.dest().map(|d| d.0))
        .collect();

    let dom = loop_analysis::DominanceChecker::new(cfg.num_blocks, &cfg.idom);
    let early_exit_exclusive = cfg.preds.row(early_exit_bi).len() == 1
        && cfg.preds.row(early_exit_bi)[0] as usize == header;
    let normal_exit_exclusive = cfg.preds.row(normal_exit_bi).len() == 1
        && cfg.preds.row(normal_exit_bi)[0] as usize == latch;

    // O2 must not buy loop throughput by imposing a large exit-phi web on
    // every short match. Price a small terminal refinement separately. No
    // loads/calls/FP, addressed labels, shared exits or successor repair.
    let compact_return = early_exit_exclusive && compact_return_eligible(func, early_exit_bi, k);
    if config.require_compact_return && !compact_return {
        return None;
    }

    let mut early_phi_seen: FxHashSet<u32> = FxHashSet::default();
    let mut early_phi_needed: Vec<(u32, IrType)> = Vec::new();
    let mut check_use = |bi: usize, v: u32| -> bool {
        if header_defs.contains(&v) {
            if early_exit_exclusive && dom.dominates(early_exit_bi, bi) {
                if early_phi_seen.insert(v) {
                    let Some(&ty) = header_def_ty.get(&v) else {
                        return false;
                    };
                    early_phi_needed.push((v, ty));
                }
                return true;
            }
            if normal_exit_exclusive && dom.dominates(normal_exit_bi, bi) {
                return true;
            }
            return false;
        }
        if latch_defs.contains(&v) {
            return normal_exit_exclusive && dom.dominates(normal_exit_bi, bi);
        }
        true
    };

    for (bi, block) in func.blocks.iter().enumerate() {
        if lp.body.contains(&bi) {
            continue;
        }
        for inst in &block.instructions {
            if let Instruction::Phi { incoming, .. } = inst {
                if bi == early_exit_bi {
                    for (op, src_lbl) in incoming {
                        if let Operand::Value(v) = op {
                            if *src_lbl == header_label {
                                if latch_defs.contains(&v.0) {
                                    return None;
                                }
                            } else if header_defs.contains(&v.0) || latch_defs.contains(&v.0) {
                                return None;
                            }
                        }
                    }
                    continue;
                }
                if bi == normal_exit_bi {
                    for (op, src_lbl) in incoming {
                        if let Operand::Value(v) = op {
                            if *src_lbl != latch_label
                                && (header_defs.contains(&v.0) || latch_defs.contains(&v.0))
                            {
                                return None;
                            }
                        }
                    }
                    continue;
                }
            }
            let mut ok = true;
            crate::backend::liveness::for_each_operand_in_instruction(inst, |o| {
                if let Operand::Value(v) = o
                    && !check_use(bi, v.0)
                {
                    ok = false;
                }
            });
            crate::backend::liveness::for_each_value_use_in_instruction(inst, |v| {
                if !check_use(bi, v.0) {
                    ok = false;
                }
            });
            if !ok {
                return None;
            }
        }
        let mut ok = true;
        crate::backend::liveness::for_each_operand_in_terminator(&block.terminator, |o| {
            if let Operand::Value(v) = o
                && !check_use(bi, v.0)
            {
                ok = false;
            }
        });
        if !ok {
            return None;
        }
    }

    let mut early_rename_blocks = Vec::new();
    let mut normal_rename_blocks = Vec::new();
    for bi in 0..func.blocks.len() {
        if lp.body.contains(&bi) {
            continue;
        }
        if early_exit_exclusive && dom.dominates(early_exit_bi, bi) {
            early_rename_blocks.push(bi);
        } else if normal_exit_exclusive && dom.dominates(normal_exit_bi, bi) {
            normal_rename_blocks.push(bi);
        }
    }

    Some(EarlyExitPlan {
        compact_return: config.compact_return && compact_return,
        header,
        latch,
        early_exit_bi,
        normal_exit_bi,
        header_true_is_latch,
        phis,
        first_non_phi,
        latch_step_indices,
        k,
        early_phi_needed,
        early_rename_blocks,
        normal_rename_blocks,
    })
}

fn apply(func: &mut IrFunction, plan: EarlyExitPlan) {
    let k = plan.k;
    let header_label = func.blocks[plan.header].label;
    let latch_label = func.blocks[plan.latch].label;
    let header_work: Vec<Instruction> =
        func.blocks[plan.header].instructions[plan.first_non_phi..].to_vec();
    let header_term = func.blocks[plan.header].terminator.clone();
    let latch_insts: Vec<Instruction> = func.blocks[plan.latch].instructions.clone();
    let latch_term = func.blocks[plan.latch].terminator.clone();

    let mut next_val = func.sound_next_value_id();
    let mut fresh_val = || {
        let v = Value(next_val);
        next_val += 1;
        v
    };
    let mut next_label = func.next_label;
    let mut step_labels: Vec<BlockId> = Vec::with_capacity(k);
    step_labels.push(header_label);
    for _ in 1..k {
        step_labels.push(BlockId(next_label));
        next_label += 1;
    }

    // Per-copy value maps for header_work and latch instructions.
    let mut header_vmaps: Vec<FxHashMap<u32, u32>> = Vec::with_capacity(k);
    for j in 0..k {
        let mut vm = FxHashMap::default();
        for inst in &header_work {
            if let Some(d) = inst.dest() {
                vm.insert(d.0, if j == 0 { d.0 } else { fresh_val().0 });
            }
        }
        header_vmaps.push(vm);
    }
    let mut latch_vmaps: Vec<FxHashMap<u32, u32>> = Vec::with_capacity(k);
    for j in 0..k {
        let mut vm = FxHashMap::default();
        if j + 1 < k {
            for &ii in &plan.latch_step_indices {
                if let Some(d) = latch_insts[ii].dest() {
                    vm.insert(d.0, fresh_val().0);
                }
            }
        } else {
            for inst in &latch_insts {
                if let Some(d) = inst.dest() {
                    vm.insert(d.0, fresh_val().0);
                }
            }
        }
        latch_vmaps.push(vm);
    }

    // Thread header phis across copies 0..=k.
    let phi_ids: FxHashSet<u32> = plan.phis.iter().map(|p| p.id).collect();
    let mut phi_vals: Vec<FxHashMap<u32, Operand>> = Vec::with_capacity(k + 1);
    let mut p0 = FxHashMap::default();
    for p in &plan.phis {
        p0.insert(p.id, Operand::Value(Value(p.id)));
    }
    phi_vals.push(p0);
    for j in 1..=k {
        let mut pj = FxHashMap::default();
        for p in &plan.phis {
            let threaded = match &p.back {
                Operand::Value(v) => {
                    if let Some(&nv) = latch_vmaps[j - 1].get(&v.0) {
                        Operand::Value(Value(nv))
                    } else if let Some(&nv) = header_vmaps[j - 1].get(&v.0) {
                        Operand::Value(Value(nv))
                    } else if phi_ids.contains(&v.0) {
                        phi_vals[j - 1]
                            .get(&v.0)
                            .cloned()
                            .unwrap_or_else(|| p.back.clone())
                    } else {
                        p.back.clone()
                    }
                }
                c => c.clone(),
            };
            pj.insert(p.id, threaded);
        }
        phi_vals.push(pj);
    }

    // Materialize const-backed phis (if any) at the top of step_j so u32->u32
    // maps handle every phi uniformly.
    let mut step_const_copies: Vec<(Vec<Instruction>, FxHashMap<u32, u32>)> = Vec::with_capacity(k);
    for j in 0..k {
        let mut copies = Vec::new();
        let mut cmap = FxHashMap::default();
        if j > 0 {
            for p in &plan.phis {
                if let Some(Operand::Const(c)) = phi_vals[j].get(&p.id) {
                    let cv = fresh_val();
                    copies.push(Instruction::Copy {
                        dest: cv,
                        src: Operand::Const(*c),
                    });
                    cmap.insert(p.id, cv.0);
                }
            }
        }
        step_const_copies.push((copies, cmap));
    }

    let make_header_map = |j: usize| -> FxHashMap<u32, u32> {
        let mut m = header_vmaps[j].clone();
        for p in &plan.phis {
            match phi_vals[j].get(&p.id) {
                Some(Operand::Value(v)) => {
                    m.insert(p.id, v.0);
                }
                Some(Operand::Const(_)) => {
                    if let Some(&cv) = step_const_copies[j].1.get(&p.id) {
                        m.insert(p.id, cv);
                    }
                }
                _ => {}
            }
        }
        m
    };
    let make_latch_map = |j: usize| -> FxHashMap<u32, u32> {
        let mut m = make_header_map(j);
        for (&old, &new) in &latch_vmaps[j] {
            m.insert(old, new);
        }
        m
    };

    // Build intermediate step blocks step_1..step_{k-1}.
    let mut new_blocks: Vec<BasicBlock> = Vec::with_capacity(k - 1);
    for j in 1..k {
        let prev_latch_map = make_latch_map(j - 1);
        let cur_header_map = make_header_map(j);
        let mut insts = Vec::with_capacity(
            plan.latch_step_indices.len() + header_work.len() + step_const_copies[j].0.len(),
        );
        for &ii in &plan.latch_step_indices {
            let mut cloned = latch_insts[ii].clone();
            replace_values_in_inst_map(&mut cloned, &prev_latch_map);
            rename_inst_dest(&mut cloned, &latch_vmaps[j - 1]);
            insts.push(cloned);
        }
        insts.extend(step_const_copies[j].0.clone());
        for inst in &header_work {
            let mut cloned = inst.clone();
            replace_values_in_inst_map(&mut cloned, &cur_header_map);
            rename_inst_dest(&mut cloned, &header_vmaps[j]);
            insts.push(cloned);
        }
        let next_target = if j + 1 < k {
            step_labels[j + 1]
        } else {
            latch_label
        };
        let mut term = header_term.clone();
        replace_values_in_terminator_map(&mut term, &cur_header_map);
        if let Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } = &mut term
        {
            if plan.header_true_is_latch {
                *true_label = next_target;
            } else {
                *false_label = next_target;
            }
        }
        let (source_spans, source_inline_ids) = step_provenance(
            &func.blocks[plan.header],
            &func.blocks[plan.latch],
            plan.first_non_phi,
            &plan.latch_step_indices,
            step_const_copies[j].0.len(),
        );
        new_blocks.push(BasicBlock {
            label: step_labels[j],
            instructions: insts,
            terminator: term,
            source_spans,
            source_inline_ids,
        });
    }

    // Rewrite header (step_0): update phi back edges and continue target.
    for inst in &mut func.blocks[plan.header].instructions[..plan.first_non_phi] {
        let Instruction::Phi { dest, incoming, .. } = inst else {
            continue;
        };
        for (op, lbl) in incoming.iter_mut() {
            if *lbl == latch_label
                && let Some(new_back) = phi_vals[k].get(&dest.0)
            {
                *op = new_back.clone();
            }
        }
    }
    if let Terminator::CondBranch {
        true_label,
        false_label,
        ..
    } = &mut func.blocks[plan.header].terminator
    {
        if plan.header_true_is_latch {
            *true_label = step_labels[1];
        } else {
            *false_label = step_labels[1];
        }
    }

    // Rewrite latch (copy k-1).
    let final_latch_map = make_latch_map(k - 1);
    let mut new_latch_insts = Vec::with_capacity(latch_insts.len());
    for inst in &latch_insts {
        let mut cloned = inst.clone();
        replace_values_in_inst_map(&mut cloned, &final_latch_map);
        rename_inst_dest(&mut cloned, &latch_vmaps[k - 1]);
        new_latch_insts.push(cloned);
    }
    let mut new_latch_term = latch_term;
    replace_values_in_terminator_map(&mut new_latch_term, &final_latch_map);
    func.blocks[plan.latch].instructions = new_latch_insts;
    // The last latch is an instruction-for-instruction clone; its original
    // line and inline provenance remain parallel and must not be erased.
    func.blocks[plan.latch].terminator = new_latch_term;

    // Repair early_exit and normal_exit phis and dominance-scoped uses.
    repair_exits(
        func,
        &plan,
        header_label,
        latch_label,
        &step_labels,
        &phi_vals,
        &header_vmaps,
        &final_latch_map,
        &mut fresh_val,
    );

    func.next_value_id = next_val;
    func.next_label = next_label.max(func.next_label);
    func.blocks.extend(new_blocks);
    if plan.compact_return {
        specialize_returns(func, plan.early_exit_bi, &step_labels);
    }
}

/// An intermediate step contains the preceding latch work, synthesized
/// constant-phi copies, then the header work. Copy the corresponding debug
/// records in that same order rather than silently losing all cloned lines.
fn step_provenance(
    header: &BasicBlock,
    latch: &BasicBlock,
    first_non_phi: usize,
    latch_steps: &[usize],
    constant_copies: usize,
) -> (Vec<Span>, Vec<u32>) {
    if !header.spans_parallel() && !latch.spans_parallel() {
        return (Vec::new(), Vec::new());
    }
    let inline = header.inline_ids_parallel() || latch.inline_ids_parallel();
    let count = latch_steps.len() + constant_copies + header.instructions.len() - first_non_phi;
    let mut spans = Vec::with_capacity(count);
    let mut ids = if inline {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let records = latch_steps
        .iter()
        .map(|&i| (latch.span_at(i), latch.inline_id_at(i)))
        .chain(std::iter::repeat_n(
            (Span::dummy(), crate::ir::instruction::NO_INLINE_INSTANCE),
            constant_copies,
        ))
        .chain(
            (first_non_phi..header.instructions.len())
                .map(|i| (header.span_at(i), header.inline_id_at(i))),
        );
    for (span, id) in records {
        spans.push(span);
        if inline {
            ids.push(id);
        }
    }
    (spans, ids)
}

/// Duplicate at most 24 scalar instructions, only on already-guarded return
/// paths. This is a register-pressure trade, not speculation or another loop
/// recognizer. Leave general CFGs and nontrivial exits on the O3 policy.
fn compact_return_eligible(func: &IrFunction, exit: usize, factor: usize) -> bool {
    let block = &func.blocks[exit];
    let scalar = |ty: IrType| ty.is_integer() && ty.size() <= 8;
    if !scalar(func.return_type)
        || !matches!(block.terminator, Terminator::Return(_))
        || block.instructions.len() > 6
        || block.instructions.len().saturating_mul(factor - 1) > 24
        || !block.instructions.iter().all(|inst| match inst {
            Instruction::BinOp { op, ty, .. } => {
                scalar(*ty)
                    && matches!(
                        op,
                        IrBinOp::Add
                            | IrBinOp::Sub
                            | IrBinOp::And
                            | IrBinOp::Or
                            | IrBinOp::Xor
                            | IrBinOp::Shl
                            | IrBinOp::LShr
                            | IrBinOp::AShr
                    )
            }
            Instruction::UnaryOp { ty, .. } => scalar(*ty),
            Instruction::Cmp { ty, .. } => scalar(*ty),
            Instruction::Cast { from_ty, to_ty, .. } => scalar(*from_ty) && scalar(*to_ty),
            Instruction::Copy { .. } => true,
            _ => false,
        })
    {
        return false;
    }
    !func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .any(|inst| match inst {
            Instruction::LabelAddr { label, .. } => *label == block.label,
            Instruction::InlineAsm { goto_labels, .. } => {
                goto_labels.iter().any(|(_, l)| *l == block.label)
            }
            _ => false,
        })
}

/// Resolve the freshly inserted exit phis per edge, then give each short
/// return a private SSA namespace. The header guard still dominates every
/// refinement (including CtzNonZero), and its loads are never hoisted.
fn specialize_returns(func: &mut IrFunction, exit: usize, steps: &[BlockId]) {
    let template = func.blocks[exit].clone();
    let first_work = template
        .instructions
        .iter()
        .position(|i| !matches!(i, Instruction::Phi { .. }))
        .unwrap_or(template.instructions.len());
    let mut next_value = func.sound_next_value_id();
    let mut copies = Vec::with_capacity(steps.len());
    for (index, &step) in steps.iter().enumerate() {
        let label = if index == 0 {
            template.label
        } else {
            let label = BlockId(func.next_label);
            func.next_label += 1;
            label
        };
        let mut vm = FxHashMap::default();
        for inst in &template.instructions[first_work..] {
            if let Some(dest) = inst.dest() {
                vm.insert(dest.0, next_value);
                next_value += 1;
            }
        }
        let mut instructions = template.instructions[first_work..].to_vec();
        let mut term = template.terminator.clone();
        for inst in &mut instructions {
            replace_values_in_inst_map(inst, &vm);
            rename_inst_dest(inst, &vm);
        }
        replace_values_in_terminator_map(&mut term, &vm);
        for phi in &template.instructions[..first_work] {
            let Instruction::Phi { dest, incoming, .. } = phi else {
                unreachable!()
            };
            let value = &incoming
                .iter()
                .find(|(_, from)| *from == step)
                .expect("unroll exit phi has one input per guarded step")
                .0;
            for inst in &mut instructions {
                replace_operand_value(inst, *dest, value.clone());
            }
            replace_terminator_value(&mut term, *dest, value.clone());
        }
        copies.push(BasicBlock {
            label,
            instructions,
            terminator: term,
            source_spans: template
                .source_spans
                .get(first_work..)
                .unwrap_or(&[])
                .to_vec(),
            source_inline_ids: template
                .source_inline_ids
                .get(first_work..)
                .unwrap_or(&[])
                .to_vec(),
        });
        let header = func.blocks.iter_mut().find(|b| b.label == step).unwrap();
        if let Terminator::CondBranch {
            true_label,
            false_label,
            ..
        } = &mut header.terminator
        {
            if *true_label == template.label {
                *true_label = label;
            }
            if *false_label == template.label {
                *false_label = label;
            }
        }
    }
    func.blocks[exit] = copies.remove(0);
    func.blocks.extend(copies);
    func.next_value_id = next_value;
}

#[allow(clippy::too_many_arguments)]
fn repair_exits(
    func: &mut IrFunction,
    plan: &EarlyExitPlan,
    header_label: BlockId,
    latch_label: BlockId,
    step_labels: &[BlockId],
    phi_vals: &[FxHashMap<u32, Operand>],
    header_vmaps: &[FxHashMap<u32, u32>],
    final_latch_map: &FxHashMap<u32, u32>,
    fresh_val: &mut impl FnMut() -> Value,
) {
    let k = plan.k;
    let subst_header_op = |op: &Operand, j: usize| -> Operand {
        match op {
            Operand::Value(v) => {
                if let Some(pv) = phi_vals[j].get(&v.0) {
                    pv.clone()
                } else if let Some(&nv) = header_vmaps[j].get(&v.0) {
                    Operand::Value(Value(nv))
                } else {
                    op.clone()
                }
            }
            c => c.clone(),
        }
    };
    for inst in &mut func.blocks[plan.early_exit_bi].instructions {
        let Instruction::Phi { incoming, .. } = inst else {
            continue;
        };
        let mut expanded = Vec::with_capacity(incoming.len() + k);
        for (op, lbl) in incoming.drain(..) {
            if lbl == header_label {
                for (j, &step_lbl) in step_labels.iter().enumerate() {
                    expanded.push((subst_header_op(&op, j), step_lbl));
                }
            } else {
                expanded.push((op, lbl));
            }
        }
        *incoming = expanded;
    }

    let mut early_rename: FxHashMap<u32, u32> = FxHashMap::default();
    for &(v_id, ty) in &plan.early_phi_needed {
        let phi_dest = fresh_val();
        let incoming: Vec<(Operand, BlockId)> = step_labels
            .iter()
            .enumerate()
            .map(|(j, &lbl)| (subst_header_op(&Operand::Value(Value(v_id)), j), lbl))
            .collect();
        func.blocks[plan.early_exit_bi].insert_inst_inline(
            0,
            Instruction::Phi {
                dest: phi_dest,
                ty,
                incoming,
            },
            Span::dummy(),
            crate::ir::instruction::NO_INLINE_INSTANCE,
        );
        early_rename.insert(v_id, phi_dest.0);
    }

    for inst in &mut func.blocks[plan.normal_exit_bi].instructions {
        let Instruction::Phi { incoming, .. } = inst else {
            continue;
        };
        for (op, lbl) in incoming.iter_mut() {
            if *lbl == latch_label {
                if let Operand::Value(v) = op {
                    if let Some(pv) = phi_vals[k - 1].get(&v.0) {
                        *op = pv.clone();
                    } else if let Some(&nv) = final_latch_map.get(&v.0) {
                        *op = Operand::Value(Value(nv));
                    }
                }
            }
        }
    }

    if !early_rename.is_empty() {
        for &bi in &plan.early_rename_blocks {
            for inst in &mut func.blocks[bi].instructions {
                if bi == plan.early_exit_bi && matches!(inst, Instruction::Phi { .. }) {
                    continue;
                }
                replace_values_in_inst_map(inst, &early_rename);
            }
            replace_values_in_terminator_map(&mut func.blocks[bi].terminator, &early_rename);
        }
    }
    for &bi in &plan.normal_rename_blocks {
        for inst in &mut func.blocks[bi].instructions {
            if bi == plan.normal_exit_bi && matches!(inst, Instruction::Phi { .. }) {
                continue;
            }
            replace_values_in_inst_map(inst, final_latch_map);
        }
        replace_values_in_terminator_map(&mut func.blocks[bi].terminator, final_latch_map);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::AddressSpace;

    fn blk(id: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(id),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    fn v(id: u32) -> Operand {
        Operand::Value(Value(id))
    }

    /// Build a `zlib_compare256_64`-shaped 2-block bottom-tested counted early-exit loop:
    ///   do { sv = *s0; mv = *s1; diff = sv ^ mv; if (diff) return len; s0+=8; s1+=8; len+=8; }
    ///   while (len < limit);
    ///   return limit;
    fn compare_loop(limit: i64, volatile_load: bool, with_store: bool) -> IrFunction {
        let mut f = IrFunction::new("cmp256".to_string(), IrType::U32, vec![], false);
        f.next_value_id = 40;
        let preheader = vec![
            Instruction::GlobalAddr {
                dest: Value(1),
                name: "S0".to_string(),
            },
            Instruction::GlobalAddr {
                dest: Value(2),
                name: "S1".to_string(),
            },
        ];
        let mut header = vec![
            Instruction::Phi {
                dest: Value(3),
                ty: IrType::U32,
                incoming: vec![
                    (Operand::Const(IrConst::I32(0)), BlockId(0)),
                    (v(15), BlockId(2)),
                ],
            },
            Instruction::Phi {
                dest: Value(4),
                ty: IrType::Ptr,
                incoming: vec![(v(1), BlockId(0)), (v(13), BlockId(2))],
            },
            Instruction::Phi {
                dest: Value(5),
                ty: IrType::Ptr,
                incoming: vec![(v(2), BlockId(0)), (v(14), BlockId(2))],
            },
            Instruction::Load {
                dest: Value(6),
                ptr: Value(4),
                ty: IrType::U64,
                seg_override: AddressSpace::Default,
                volatile: volatile_load,
            },
            Instruction::Load {
                dest: Value(7),
                ptr: Value(5),
                ty: IrType::U64,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            Instruction::BinOp {
                dest: Value(8),
                op: IrBinOp::Xor,
                lhs: v(6),
                rhs: v(7),
                ty: IrType::U64,
            },
            Instruction::Cmp {
                dest: Value(9),
                op: IrCmpOp::Ne,
                lhs: v(8),
                rhs: Operand::Const(IrConst::I64(0)),
                ty: IrType::U64,
            },
        ];
        if with_store {
            header.push(Instruction::Store {
                ptr: Value(4),
                val: v(8),
                ty: IrType::U64,
                seg_override: AddressSpace::Default,
                volatile: false,
            });
        }
        let latch = vec![
            Instruction::GetElementPtr {
                dest: Value(13),
                base: Value(4),
                offset: Operand::Const(IrConst::I64(8)),
                ty: IrType::I8,
            },
            Instruction::GetElementPtr {
                dest: Value(14),
                base: Value(5),
                offset: Operand::Const(IrConst::I64(8)),
                ty: IrType::I8,
            },
            Instruction::BinOp {
                dest: Value(15),
                op: IrBinOp::Add,
                lhs: v(3),
                rhs: Operand::Const(IrConst::I32(8)),
                ty: IrType::U32,
            },
            Instruction::Cmp {
                dest: Value(16),
                op: IrCmpOp::Ult,
                lhs: v(15),
                rhs: Operand::Const(IrConst::I32(limit as i32)),
                ty: IrType::U32,
            },
        ];
        // Early exit uses BOTH `len` (Value(3)) and `diff` (Value(8)) defined in header.
        let early_exit = vec![
            Instruction::Cast {
                dest: Value(20),
                src: v(8),
                from_ty: IrType::U64,
                to_ty: IrType::U32,
            },
            Instruction::BinOp {
                dest: Value(21),
                op: IrBinOp::Add,
                lhs: v(3),
                rhs: v(20),
                ty: IrType::U32,
            },
        ];
        f.blocks = vec![
            blk(0, preheader, Terminator::Branch(BlockId(1))),
            blk(
                1,
                header,
                Terminator::CondBranch {
                    cond: v(9),
                    true_label: BlockId(3),
                    false_label: BlockId(2),
                },
            ),
            blk(
                2,
                latch,
                Terminator::CondBranch {
                    cond: v(16),
                    true_label: BlockId(1),
                    false_label: BlockId(4),
                },
            ),
            blk(3, early_exit, Terminator::Return(Some(v(21)))),
            blk(
                4,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I32(limit as i32)))),
            ),
        ];
        f.next_label = 5;
        f
    }

    #[test]
    fn unrolls_compare256_eight_times_with_exact_early_exit_phis() {
        let mut f = compare_loop(256, false, false);
        let cfg = CfgAnalysis::build(&f);
        let loops = loop_analysis::merge_loops_by_header(loop_analysis::find_natural_loops(
            cfg.num_blocks,
            &cfg.preds,
            &cfg.succs,
            &cfg.idom,
        ));
        assert_eq!(loops.len(), 1);
        assert!(try_unroll(
            &mut f,
            &loops[0],
            &cfg,
            Config {
                max_factor: 8,
                ..Config::default()
            }
        ));
        // Original 5 blocks + 7 intermediate step blocks = 12 blocks.
        assert_eq!(f.blocks.len(), 12);
        // Early-exit block (index 3) must have 2 new phis (for len and diff),
        // each with 8 incoming edges (one per step).
        let early_phis: Vec<_> = f.blocks[3]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Phi { incoming, .. } => Some(incoming.len()),
                _ => None,
            })
            .collect();
        assert_eq!(early_phis, vec![8, 8]);
        // Only the single latch (index 2) keeps the loop-limit Ult compare.
        let limit_cmps = f
            .blocks
            .iter()
            .flat_map(|b| b.instructions.iter())
            .filter(|i| {
                matches!(
                    i,
                    Instruction::Cmp {
                        op: IrCmpOp::Ult,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(limit_cmps, 1);
        // IR verifier must accept the rewritten CFG & SSA form.
        let mut violations = Vec::new();
        crate::passes::verify::verify_function(&f, "early_exit_unroll", &mut violations);
        assert!(violations.is_empty(), "IR violations: {violations:?}");
        // Idempotent: body now has 9 blocks, so a second call is a no-op.
        let cfg2 = CfgAnalysis::build(&f);
        let loops2 = loop_analysis::merge_loops_by_header(loop_analysis::find_natural_loops(
            cfg2.num_blocks,
            &cfg2.preds,
            &cfg2.succs,
            &cfg2.idom,
        ));
        assert_eq!(loops2.len(), 1);
        assert!(!try_unroll(
            &mut f,
            &loops2[0],
            &cfg2,
            Config {
                max_factor: 8,
                ..Config::default()
            }
        ));
    }

    #[test]
    fn capped_factors_repair_all_exit_edges_and_one_disables_without_mutation() {
        for cap in [0, 1, 2, 4] {
            let mut f = compare_loop(256, false, false);
            let before = format!("{f:?}");
            let count = super::super::unroll_early_exit_loops(
                &mut f,
                Config {
                    max_factor: cap,
                    ..Config::default()
                },
            );
            if cap < 2 {
                assert_eq!(count, 0);
                assert_eq!(format!("{f:?}"), before);
                continue;
            }
            assert_eq!(count, 1);
            assert_eq!(f.blocks.len(), 5 + cap - 1);
            for inst in &f.blocks[3].instructions {
                if let Instruction::Phi { incoming, .. } = inst {
                    assert_eq!(incoming.len(), cap);
                }
            }
            let mut violations = Vec::new();
            crate::passes::verify::verify_function(&f, "capped_early_exit", &mut violations);
            assert!(violations.is_empty(), "IR violations: {violations:?}");
            assert_eq!(
                super::super::unroll_early_exit_loops(
                    &mut f,
                    Config {
                        max_factor: cap,
                        ..Config::default()
                    }
                ),
                0
            );
        }
    }

    #[test]
    fn compact_returns_keep_guards_and_private_ssa_at_each_budget_and_polarity() {
        for factor in [2, 4, 8] {
            for invert in [false, true] {
                let mut f = compare_loop(256, false, false);
                if invert
                    && let Terminator::CondBranch {
                        true_label,
                        false_label,
                        ..
                    } = &mut f.blocks[1].terminator
                {
                    std::mem::swap(true_label, false_label);
                }
                f.blocks[3].source_spans = vec![Span::dummy(); 2];
                f.blocks[3].source_inline_ids = vec![crate::ir::instruction::NO_INLINE_INSTANCE; 2];
                let config = Config {
                    max_factor: factor,
                    compact_return: true,
                    require_compact_return: true,
                };
                assert_eq!(super::super::unroll_early_exit_loops(&mut f, config), 1);
                let returns: Vec<_> = f
                    .blocks
                    .iter()
                    .filter(|b| {
                        matches!(b.terminator, Terminator::Return(_)) && !b.instructions.is_empty()
                    })
                    .collect();
                assert_eq!(returns.len(), factor);
                for block in returns {
                    assert_eq!(block.instructions.len(), 2);
                    assert_eq!(block.source_spans.len(), 2);
                    assert_eq!(block.source_inline_ids.len(), 2);
                    assert!(
                        block
                            .instructions
                            .iter()
                            .all(|i| !matches!(i, Instruction::Phi { .. }))
                    );
                    assert!(f.blocks.iter().any(|b| matches!(&b.terminator,
                        Terminator::CondBranch { true_label, false_label, .. }
                        if *true_label == block.label || *false_label == block.label)));
                }
                let mut violations = Vec::new();
                crate::passes::verify::verify_function(&f, "compact_early_exit", &mut violations);
                assert!(violations.is_empty(), "{violations:?}");
                assert_eq!(super::super::unroll_early_exit_loops(&mut f, config), 0);
            }
        }
    }

    #[test]
    fn cloned_steps_and_final_latch_preserve_line_and_inline_provenance() {
        for factor in [2, 4, 8] {
            let mut f = compare_loop(256, false, false);
            f.debug_inline_instances = (0..2)
                .map(|i| crate::ir::module::DebugInlineInstance {
                    callee: format!("reader{i}"),
                    call_span: Span::new(1, 2, 1),
                    decl_span: Span::new(3, 4, 1),
                    parent: None,
                    declared_inline: true,
                })
                .collect();
            for bi in [1, 2, 3] {
                let b = &mut f.blocks[bi];
                b.source_spans = (0..b.instructions.len())
                    .map(|ii| {
                        let start = (bi * 100 + ii) as u32;
                        Span::new(start, start + 1, 1)
                    })
                    .collect();
                b.source_inline_ids = (0..b.instructions.len())
                    .map(|ii| (ii % 2) as u32)
                    .collect();
            }
            let header = f.blocks[1].clone();
            let latch = f.blocks[2].clone();
            let expected_spans: Vec<_> = latch.source_spans[..3]
                .iter()
                .chain(&header.source_spans[3..])
                .copied()
                .collect();
            let expected_ids: Vec<_> = latch.source_inline_ids[..3]
                .iter()
                .chain(&header.source_inline_ids[3..])
                .copied()
                .collect();
            assert_eq!(
                super::super::unroll_early_exit_loops(
                    &mut f,
                    Config {
                        max_factor: factor,
                        compact_return: true,
                        require_compact_return: true,
                    }
                ),
                1
            );
            let steps: Vec<_> = f
                .blocks
                .iter()
                .filter(|b| {
                    b.label.0 >= 5
                        && b.instructions
                            .iter()
                            .any(|i| matches!(i, Instruction::Load { .. }))
                })
                .collect();
            assert_eq!(steps.len(), factor - 1);
            for b in steps {
                assert_eq!(b.source_spans, expected_spans);
                assert_eq!(b.source_inline_ids, expected_ids);
            }
            assert_eq!(f.blocks[2].source_spans, latch.source_spans);
            assert_eq!(f.blocks[2].source_inline_ids, latch.source_inline_ids);
            let mut violations = Vec::new();
            crate::passes::verify::verify_function(&f, "early_exit_debug", &mut violations);
            assert!(violations.is_empty(), "{violations:?}");
        }
    }

    #[test]
    fn step_provenance_handles_synthetic_and_partially_untracked_work() {
        let mut f = compare_loop(256, false, false);
        assert_eq!(
            step_provenance(&f.blocks[1], &f.blocks[2], 3, &[0, 1, 2], 2),
            (Vec::new(), Vec::new())
        );
        f.blocks[2].source_spans = vec![Span::new(11, 12, 2); 4];
        let (spans, ids) = step_provenance(&f.blocks[1], &f.blocks[2], 3, &[0, 1, 2], 2);
        assert_eq!(spans.len(), 9);
        assert_eq!(&spans[..3], &[Span::new(11, 12, 2); 3]);
        assert!(spans[3..].iter().all(|s| *s == Span::dummy()));
        assert!(ids.is_empty());
    }

    #[test]
    fn compact_return_rejects_memory_expensive_large_and_addressed_exits() {
        let mut variants = Vec::new();
        let mut memory = compare_loop(256, false, false);
        memory.blocks[3].instructions.push(Instruction::Load {
            dest: Value(30),
            ptr: Value(4),
            ty: IrType::U64,
            seg_override: AddressSpace::Default,
            volatile: false,
        });
        variants.push(memory);
        let mut costly = compare_loop(256, false, false);
        if let Instruction::BinOp { op, .. } = &mut costly.blocks[3].instructions[1] {
            *op = IrBinOp::UDiv;
        }
        variants.push(costly);
        let mut large = compare_loop(256, false, false);
        for id in 30..36 {
            large.blocks[3].instructions.push(Instruction::Copy {
                dest: Value(id),
                src: v(3),
            });
        }
        variants.push(large);
        let mut addressed = compare_loop(256, false, false);
        addressed.blocks[0]
            .instructions
            .push(Instruction::LabelAddr {
                dest: Value(30),
                label: BlockId(3),
            });
        variants.push(addressed);
        let mut nonterminal = compare_loop(256, false, false);
        nonterminal.blocks[3].terminator = Terminator::Branch(BlockId(4));
        variants.push(nonterminal);
        for mut f in variants {
            let before = format!("{f:?}");
            assert!(!compact_return_eligible(&f, 3, 4));
            assert_eq!(
                super::super::unroll_early_exit_loops(
                    &mut f,
                    Config {
                        max_factor: 4,
                        compact_return: true,
                        require_compact_return: true,
                    }
                ),
                0
            );
            assert_eq!(format!("{f:?}"), before);
        }
        let mut f = compare_loop(256, false, false);
        for id in 30..33 {
            f.blocks[3].instructions.push(Instruction::Copy {
                dest: Value(id),
                src: v(3),
            });
        }
        assert!(compact_return_eligible(&f, 3, 4));
        assert!(
            !compact_return_eligible(&f, 3, 8),
            "24 added scalar instructions is a real cap"
        );
    }

    #[test]
    fn declines_non_divisible_volatile_and_store_loops() {
        // Odd trip count (24 = 3 * 8 -> 3 trips): not divisible by 2/4/8.
        for (name, mut f) in [
            ("odd_trip", compare_loop(24, false, false)),
            ("volatile", compare_loop(256, true, false)),
            ("has_store", compare_loop(256, false, true)),
        ] {
            let cfg = CfgAnalysis::build(&f);
            let loops = loop_analysis::merge_loops_by_header(loop_analysis::find_natural_loops(
                cfg.num_blocks,
                &cfg.preds,
                &cfg.succs,
                &cfg.idom,
            ));
            assert!(
                !try_unroll(
                    &mut f,
                    &loops[0],
                    &cfg,
                    Config {
                        max_factor: 8,
                        ..Config::default()
                    }
                ),
                "{name} must decline"
            );
        }
    }

    #[test]
    fn do_while_trip_rejects_unsigned_wrap() {
        assert_eq!(
            do_while_trip(0, 256, IrCmpOp::Ult, 8, IrType::U32),
            Some(32)
        );
        assert_eq!(
            do_while_trip(0xFFFF_FFF8u32 as i64, 256, IrCmpOp::Ult, 8, IrType::U32),
            None
        );
    }
}
