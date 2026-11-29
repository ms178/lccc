//! Vectorize counted `BitTest` + XOR reductions over small in-bounds tables.
//!
//! Recognizes the GF(2) linear-map inner loop shape (after `if_convert`):
//! ```text
//!   acc = acc_init;
//!   for (iv = 0; iv < K; ++iv)          // K in {8, 16, 24, 32}
//!       if (BitTest(mask, iv))
//!           acc ^= table[iv];           // 32-bit load, proven >= 4*K bytes
//! ```
//! and lowers it directly on AVX2 into `K / 8` straight-line 256-bit chunks:
//! `vpbroadcastd` -> `vpsrld` (by `8*c`) -> `vpsllvd([31..24])` -> `vpsrad $31`
//! -> `vmovdqu` -> `vpand`, tree-XORed and folded with `VecHorizontalXorI32x8`.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::source::Span;
use crate::common::types::{AddressSpace, IrType};
use crate::ir::analysis::CfgAnalysis;
use crate::ir::instruction::{Instruction, Operand, Terminator, Value};
use crate::ir::intrinsics::IntrinsicOp;
use crate::ir::ops::{IrBinOp, IrCmpOp};
use crate::ir::reexports::{IrConst, IrFunction};
use crate::passes::loop_analysis::NaturalLoop;
use crate::passes::module_symbol_facts::ModuleSymbolFacts;

struct BitTestXorPattern {
    header_idx: usize,
    body_idx: usize,
    exit_lbl: crate::ir::instruction::BlockId,
    acc: Value,
    acc_ty: IrType,
    acc_init: Operand,
    limit_elems: usize,
    mask_op: Operand,
    base_op: Operand,
    base_disp: i64,
}

fn is_int32(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::U32)
}

fn is_counter_ty(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64)
}

fn op_is_value(op: &Operand, id: u32) -> bool {
    matches!(op, Operand::Value(v) if v.0 == id)
}

fn op_is_const_val(op: &Operand, expected: i64) -> bool {
    matches!(op, Operand::Const(c) if c.to_i64() == Some(expected))
}

fn resolve_proven_base(
    func: &IrFunction,
    cfg: &CfgAnalysis,
    dom: &crate::ir::analysis::DominanceChecker,
    header_idx: usize,
    symbol_facts: &ModuleSymbolFacts,
    start: Value,
    min_bytes: usize,
) -> Option<(Operand, i64)> {
    let multi_def = crate::passes::gvn::find_multi_def_values(func);
    let _ = cfg;
    let mut defs: FxHashMap<u32, (usize, &Instruction)> = FxHashMap::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        for inst in &block.instructions {
            if let Some(d) = inst.dest()
                && !multi_def.contains(&d.0)
            {
                defs.insert(d.0, (bi, inst));
            }
        }
    }
    let mut cur = start;
    let mut disp: i64 = 0;
    for _ in 0..8 {
        if multi_def.contains(&cur.0) {
            return None;
        }
        match defs.get(&cur.0).copied() {
            Some((
                _,
                Instruction::Copy {
                    src: Operand::Value(s),
                    ..
                },
            )) => {
                cur = *s;
            }
            Some((
                _,
                Instruction::GetElementPtr {
                    base,
                    offset: Operand::Const(c),
                    ..
                },
            )) => {
                let off = c.to_i64()?;
                disp = disp.checked_add(off)?;
                cur = *base;
            }
            Some((
                bi,
                Instruction::Alloca {
                    size,
                    volatile: false,
                    semantic_volatile: false,
                    ..
                },
            )) if dom.dominates(bi, header_idx) => {
                let need = i64::try_from(min_bytes).ok()?;
                if disp >= 0 && disp.checked_add(need)? <= *size as i64 {
                    return Some((Operand::Value(cur), disp));
                }
                return None;
            }
            Some((bi, Instruction::GlobalAddr { name, .. })) if dom.dominates(bi, header_idx) => {
                let min_obj = symbol_facts.global_min_bytes(name)?;
                let ud = usize::try_from(disp).ok()?;
                if ud.checked_add(min_bytes)? <= min_obj {
                    return Some((Operand::Value(cur), disp));
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

fn analyze(
    func: &IrFunction,
    loop_info: &NaturalLoop,
    cfg: &CfgAnalysis,
    symbol_facts: &ModuleSymbolFacts,
) -> Option<BitTestXorPattern> {
    if loop_info.body.len() != 2 {
        return None;
    }
    let header_idx = loop_info.header;
    let body_idx = *loop_info.body.iter().find(|&&b| b != header_idx)?;
    if cfg.preds.len(header_idx) != 2 || cfg.preds.len(body_idx) != 1 {
        return None;
    }
    if cfg.preds.row(body_idx)[0] as usize != header_idx {
        return None;
    }

    let header_block = &func.blocks[header_idx];
    let body_block = &func.blocks[body_idx];
    let header_lbl = header_block.label;
    let body_lbl = body_block.label;

    let Terminator::Branch(back_lbl) = body_block.terminator else {
        return None;
    };
    if back_lbl != header_lbl {
        return None;
    }

    let Terminator::CondBranch {
        cond: Operand::Value(cmp_val),
        true_label,
        false_label,
    } = header_block.terminator
    else {
        return None;
    };
    if true_label != body_lbl || false_label == header_lbl || false_label == body_lbl {
        return None;
    }
    let exit_lbl = false_label;

    // Header must hold exactly two Phis (acc, iv) and one Cmp.
    let mut phis = Vec::new();
    let mut cmp_inst: Option<(Value, IrCmpOp, Operand, Operand, IrType)> = None;
    for inst in &header_block.instructions {
        match inst {
            Instruction::Phi { dest, ty, incoming } => phis.push((*dest, *ty, incoming)),
            Instruction::Cmp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } if *dest == cmp_val && cmp_inst.is_none() => {
                cmp_inst = Some((*dest, *op, *lhs, *rhs, *ty));
            }
            _ => return None,
        }
    }
    if phis.len() != 2 {
        return None;
    }
    let (_, cmp_op, cmp_lhs, cmp_rhs, cmp_ty) = cmp_inst?;
    if !is_counter_ty(cmp_ty) {
        return None;
    }

    // Identify iv vs acc among the two Phis.
    let mut iv_phi: Option<(Value, IrType, Value)> = None;
    let mut acc_phi: Option<(Value, IrType, Operand, Value)> = None;

    for &(dest, ty, incoming) in &phis {
        if incoming.len() != 2 {
            return None;
        }
        let mut init_op = None;
        let mut back_op = None;
        for (op, lbl) in incoming {
            if *lbl == body_lbl {
                back_op = Some(*op);
            } else {
                init_op = Some(*op);
            }
        }
        let (Some(init), Some(Operand::Value(back_v))) = (init_op, back_op) else {
            return None;
        };

        let cmp_matches_iv = match (cmp_op, cmp_lhs, cmp_rhs) {
            (IrCmpOp::Ult | IrCmpOp::Slt, Operand::Value(l), Operand::Const(c)) => {
                l == dest && matches!(c.to_i64(), Some(8 | 16 | 24 | 32))
            }
            (IrCmpOp::Ugt | IrCmpOp::Sgt, Operand::Const(c), Operand::Value(r)) => {
                r == dest && matches!(c.to_i64(), Some(8 | 16 | 24 | 32))
            }
            _ => false,
        };
        if cmp_matches_iv && iv_phi.is_none() && op_is_const_val(&init, 0) && is_counter_ty(ty) {
            iv_phi = Some((dest, ty, back_v));
        } else if acc_phi.is_none() && is_int32(ty) {
            acc_phi = Some((dest, ty, init, back_v));
        } else {
            return None;
        }
    }

    let (iv, _iv_ty, next_iv) = iv_phi?;
    let (acc, acc_ty, acc_init, next_acc) = acc_phi?;
    let limit_elems = match (cmp_op, cmp_lhs, cmp_rhs) {
        (IrCmpOp::Ult | IrCmpOp::Slt, _, Operand::Const(c))
        | (IrCmpOp::Ugt | IrCmpOp::Sgt, Operand::Const(c), _) => c.to_i64()? as usize,
        _ => return None,
    };

    // Everything defined in header/body.
    let mut loop_defs: FxHashMap<u32, &Instruction> = FxHashMap::default();
    for inst in &header_block.instructions {
        if let Some(d) = inst.dest() {
            loop_defs.insert(d.0, inst);
        }
    }
    for inst in &body_block.instructions {
        if let Some(d) = inst.dest() {
            if loop_defs.insert(d.0, inst).is_some() {
                return None;
            }
        } else {
            return None;
        }
    }

    let is_loop_val = |v: Value| loop_defs.contains_key(&v.0);
    let op_invariant = |op: &Operand| match op {
        Operand::Const(_) => true,
        Operand::Value(v) => !is_loop_val(*v),
    };
    if !op_invariant(&acc_init) {
        return None;
    }

    // Match the exact instruction chain inside `body_block`.
    let (mask_op, base_v) =
        match_bittest_xor_body(body_block, &loop_defs, iv, acc, next_iv, next_acc)?;

    // Reject if any loop value other than `acc` escapes outside `{header, body}`.
    for (bi, block) in func.blocks.iter().enumerate() {
        if bi == header_idx || bi == body_idx {
            continue;
        }
        for inst in &block.instructions {
            let mut escaped = false;
            inst.for_each_used_value(|uid| {
                if uid != acc.0 && loop_defs.contains_key(&uid) {
                    escaped = true;
                }
            });
            if escaped {
                return None;
            }
        }
        let mut term_escaped = false;
        block.terminator.for_each_used_value(|uid| {
            if uid != acc.0 && loop_defs.contains_key(&uid) {
                term_escaped = true;
            }
        });
        if term_escaped {
            return None;
        }
    }

    let dom = crate::ir::analysis::DominanceChecker::new(cfg.num_blocks, &cfg.idom);
    let (base_op, base_disp) = resolve_proven_base(
        func,
        cfg,
        &dom,
        header_idx,
        symbol_facts,
        base_v,
        limit_elems * 4,
    )?;
    let mask_op = match mask_op {
        Operand::Const(c) => Operand::Const(IrConst::I32(c.to_i64()? as i32)),
        Operand::Value(v) => Operand::Value(v),
    };

    Some(BitTestXorPattern {
        header_idx,
        body_idx,
        exit_lbl,
        acc,
        acc_ty,
        acc_init,
        limit_elems,
        mask_op,
        base_op,
        base_disp,
    })
}

fn match_bittest_xor_body(
    body_block: &crate::ir::instruction::BasicBlock,
    loop_defs: &FxHashMap<u32, &Instruction>,
    iv: Value,
    acc: Value,
    next_iv: Value,
    next_acc: Value,
) -> Option<(Operand, Value)> {
    let is_loop_val = |v: Value| loop_defs.contains_key(&v.0);
    let op_invariant = |op: &Operand| match op {
        Operand::Const(_) => true,
        Operand::Value(v) => !is_loop_val(*v),
    };
    let mut recognized: FxHashSet<u32> = FxHashSet::default();

    // 1. next_iv = iv + 1
    match loop_defs.get(&next_iv.0).copied()? {
        Instruction::BinOp {
            op: IrBinOp::Add,
            lhs,
            rhs,
            ..
        } if (op_is_value(lhs, iv.0) && op_is_const_val(rhs, 1))
            || (op_is_value(rhs, iv.0) && op_is_const_val(lhs, 1)) =>
        {
            recognized.insert(next_iv.0);
        }
        _ => return None,
    }

    // 2. next_acc = Select(btest, xored, acc)
    let (btest_v, xored_v) = match loop_defs.get(&next_acc.0).copied()? {
        Instruction::Select {
            cond: Operand::Value(c),
            true_val: Operand::Value(tv),
            false_val: Operand::Value(fv),
            ty,
            ..
        } if *fv == acc && is_int32(*ty) => {
            recognized.insert(next_acc.0);
            (*c, *tv)
        }
        _ => return None,
    };

    // 3. btest = BitTest(mask_op, iv_or_cast)
    let mask_op = match loop_defs.get(&btest_v.0).copied()? {
        Instruction::BinOp {
            op: IrBinOp::BitTest,
            lhs,
            rhs,
            ty,
            ..
        } if is_int32(*ty) && op_invariant(lhs) => {
            recognized.insert(btest_v.0);
            match rhs {
                Operand::Value(rv) if *rv == iv => {}
                Operand::Value(rv) => match loop_defs.get(&rv.0).copied()? {
                    Instruction::Cast {
                        src: Operand::Value(s),
                        from_ty,
                        to_ty,
                        ..
                    } if *s == iv
                        && from_ty.is_integer()
                        && from_ty.size() >= 4
                        && to_ty.is_integer()
                        && to_ty.size() >= 4 =>
                    {
                        recognized.insert(rv.0);
                    }
                    _ => return None,
                },
                Operand::Const(_) => return None,
            }
            *lhs
        }
        _ => return None,
    };

    // 4. xored = Xor(acc, loaded) | Xor(loaded, acc)
    let loaded_v = match loop_defs.get(&xored_v.0).copied()? {
        Instruction::BinOp {
            op: IrBinOp::Xor,
            lhs: Operand::Value(l),
            rhs: Operand::Value(r),
            ty,
            ..
        } if is_int32(*ty) => {
            recognized.insert(xored_v.0);
            if *l == acc {
                *r
            } else if *r == acc {
                *l
            } else {
                return None;
            }
        }
        _ => return None,
    };

    // 5. loaded = Load(gep, U32|I32, Default, volatile=false)
    let gep_v = match loop_defs.get(&loaded_v.0).copied()? {
        Instruction::Load {
            ptr,
            ty,
            seg_override: AddressSpace::Default,
            volatile: false,
            ..
        } if is_int32(*ty) => {
            recognized.insert(loaded_v.0);
            *ptr
        }
        _ => return None,
    };

    // 6. gep = GetElementPtr(base, byte_off)
    let (base_v, byte_off_v) = match loop_defs.get(&gep_v.0).copied()? {
        Instruction::GetElementPtr {
            base,
            offset: Operand::Value(off),
            ..
        } if !is_loop_val(*base) => {
            recognized.insert(gep_v.0);
            (*base, *off)
        }
        _ => return None,
    };

    // 7. byte_off = idx << 2 | idx * 4, where idx is iv or Cast(iv -> 64-bit)
    let idx_v = match loop_defs.get(&byte_off_v.0).copied()? {
        Instruction::BinOp {
            op: IrBinOp::Shl,
            lhs: Operand::Value(l),
            rhs,
            ..
        } if op_is_const_val(rhs, 2) => {
            recognized.insert(byte_off_v.0);
            *l
        }
        Instruction::BinOp {
            op: IrBinOp::Mul,
            lhs,
            rhs,
            ..
        } => {
            let v = if op_is_const_val(rhs, 4)
                && let Operand::Value(l) = lhs
            {
                *l
            } else if op_is_const_val(lhs, 4)
                && let Operand::Value(r) = rhs
            {
                *r
            } else {
                return None;
            };
            recognized.insert(byte_off_v.0);
            v
        }
        _ => return None,
    };

    if idx_v != iv {
        match loop_defs.get(&idx_v.0).copied()? {
            Instruction::Cast {
                src: Operand::Value(s),
                from_ty,
                to_ty,
                ..
            } if *s == iv
                && from_ty.is_integer()
                && from_ty.size() >= 4
                && to_ty.is_integer()
                && to_ty.size() == 8 =>
            {
                recognized.insert(idx_v.0);
            }
            _ => return None,
        }
    }

    // Reject if any instruction in body_block is unrecognized.
    if body_block
        .instructions
        .iter()
        .any(|inst| inst.dest().is_none_or(|d| !recognized.contains(&d.0)))
    {
        return None;
    }
    Some((mask_op, base_v))
}

fn transform(func: &mut IrFunction, pat: &BitTestXorPattern) -> usize {
    let mut next_id = || {
        let v = Value(func.next_value_id);
        func.next_value_id += 1;
        v
    };
    let mut insts = Vec::with_capacity(28);
    let span = Span::dummy();

    let vec_mask = next_id();
    insts.push(Instruction::Intrinsic {
        dest: Some(vec_mask),
        op: IntrinsicOp::VecBroadcastI32x8,
        dest_ptr: None,
        args: vec![pat.mask_op],
    });

    // Little-endian [31, 30, 29, 28, 27, 26, 25, 24]: `vpsllvd` moves bit `j`
    // of the shifted byte directly into sign bit 31 for `vpsrad $31`.
    let shift_bytes: Vec<Operand> = (0..32)
        .map(|i| {
            let byte = if i % 4 == 0 { 31 - (i / 4) as i8 } else { 0 };
            Operand::Const(IrConst::I8(byte))
        })
        .collect();
    let vec_shifts = next_id();
    insts.push(Instruction::Intrinsic {
        dest: Some(vec_shifts),
        op: IntrinsicOp::VecConstI8x32,
        dest_ptr: None,
        args: shift_bytes,
    });

    let n_chunks = pat.limit_elems / 8;
    let mut chunk_vals = Vec::with_capacity(n_chunks);
    for c in 0..n_chunks {
        let shifted_mask = if c == 0 {
            vec_mask
        } else {
            let m = next_id();
            insts.push(Instruction::Intrinsic {
                dest: Some(m),
                op: IntrinsicOp::VecLShrI32x8,
                dest_ptr: None,
                args: vec![
                    Operand::Value(vec_mask),
                    Operand::Const(IrConst::I32((c * 8) as i32)),
                ],
            });
            m
        };
        let sign_bit = next_id();
        insts.push(Instruction::Intrinsic {
            dest: Some(sign_bit),
            op: IntrinsicOp::VecShlvI32x8,
            dest_ptr: None,
            args: vec![Operand::Value(shifted_mask), Operand::Value(vec_shifts)],
        });
        let lane_mask = next_id();
        insts.push(Instruction::Intrinsic {
            dest: Some(lane_mask),
            op: IntrinsicOp::VecAShrI32x8,
            dest_ptr: None,
            args: vec![Operand::Value(sign_bit), Operand::Const(IrConst::I32(31))],
        });
        let loaded = next_id();
        insts.push(Instruction::Intrinsic {
            dest: Some(loaded),
            op: IntrinsicOp::VecLoadI32x8,
            dest_ptr: None,
            args: vec![
                pat.base_op,
                Operand::Const(IrConst::I64(0)),
                Operand::Const(IrConst::I64(pat.base_disp + (c as i64) * 32)),
            ],
        });
        let masked = next_id();
        insts.push(Instruction::Intrinsic {
            dest: Some(masked),
            op: IntrinsicOp::VecAndI32x8,
            dest_ptr: None,
            args: vec![Operand::Value(loaded), Operand::Value(lane_mask)],
        });
        chunk_vals.push(masked);
    }

    // Tree-reduce chunks to minimize dependency depth.
    while chunk_vals.len() > 1 {
        let mut next_level = Vec::with_capacity(chunk_vals.len().div_ceil(2));
        for pair in chunk_vals.chunks(2) {
            if pair.len() == 2 {
                let x = next_id();
                insts.push(Instruction::Intrinsic {
                    dest: Some(x),
                    op: IntrinsicOp::VecXorI32x8,
                    dest_ptr: None,
                    args: vec![Operand::Value(pair[0]), Operand::Value(pair[1])],
                });
                next_level.push(x);
            } else {
                next_level.push(pair[0]);
            }
        }
        chunk_vals = next_level;
    }

    let hxor = next_id();
    insts.push(Instruction::Intrinsic {
        dest: Some(hxor),
        op: IntrinsicOp::VecHorizontalXorI32x8,
        dest_ptr: None,
        args: vec![Operand::Value(chunk_vals[0])],
    });

    if op_is_const_val(&pat.acc_init, 0) {
        insts.push(Instruction::Copy {
            dest: pat.acc,
            src: Operand::Value(hxor),
        });
    } else {
        insts.push(Instruction::BinOp {
            dest: pat.acc,
            op: IrBinOp::Xor,
            lhs: Operand::Value(hxor),
            rhs: pat.acc_init,
            ty: pat.acc_ty,
        });
    }

    let count = insts.len();
    let hdr = &mut func.blocks[pat.header_idx];
    hdr.instructions.clear();
    hdr.source_spans.clear();
    hdr.source_inline_ids.clear();
    for inst in insts {
        hdr.push_inst(inst, span);
    }
    hdr.terminator = Terminator::Branch(pat.exit_lbl);

    let body = &mut func.blocks[pat.body_idx];
    body.instructions.clear();
    body.source_spans.clear();
    body.source_inline_ids.clear();
    body.terminator = Terminator::Unreachable;
    count
}

pub(super) fn try_transform(
    func: &mut IrFunction,
    loop_info: &NaturalLoop,
    cfg: &CfgAnalysis,
    symbol_facts: &ModuleSymbolFacts,
) -> usize {
    let Some(pat) = analyze(func, loop_info, cfg, symbol_facts) else {
        return 0;
    };
    transform(func, &pat)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::instruction::{BasicBlock, BlockId};
    use crate::ir::reexports::IrFunction;
    use crate::passes::loop_analysis;

    fn new_block(label: BlockId) -> BasicBlock {
        BasicBlock {
            label,
            instructions: Vec::new(),
            terminator: Terminator::Unreachable,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    fn build_apply_map_ir(limit: i64, ptr_is_alloca: bool) -> IrFunction {
        let mut func = IrFunction::new("apply_map_test".to_string(), IrType::U32, vec![], false);
        let entry_lbl = BlockId(0);
        let hdr_lbl = BlockId(1);
        let body_lbl = BlockId(2);
        let exit_lbl = BlockId(3);

        let table = Value(0);
        let mask = Value(1);
        let acc = Value(2);
        let iv = Value(3);
        let cmp = Value(4);
        let btest = Value(5);
        let idx64 = Value(6);
        let off = Value(7);
        let gep = Value(8);
        let ld = Value(9);
        let xored = Value(10);
        let next_acc = Value(11);
        let next_iv = Value(12);
        func.next_value_id = 13;

        let mut b0 = new_block(entry_lbl);
        if ptr_is_alloca {
            b0.push_inst(
                Instruction::Alloca {
                    dest: table,
                    ty: IrType::Ptr,
                    size: 128,
                    align: 4,
                    volatile: false,
                    semantic_volatile: false,
                },
                Span::dummy(),
            );
        } else {
            b0.push_inst(
                Instruction::ParamRef {
                    dest: table,
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                Span::dummy(),
            );
        }
        b0.push_inst(
            Instruction::ParamRef {
                dest: mask,
                param_idx: 1,
                ty: IrType::U32,
            },
            Span::dummy(),
        );
        b0.terminator = Terminator::Branch(hdr_lbl);

        let mut b1 = new_block(hdr_lbl);
        b1.push_inst(
            Instruction::Phi {
                dest: acc,
                ty: IrType::U32,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), entry_lbl),
                    (Operand::Value(next_acc), body_lbl),
                ],
            },
            Span::dummy(),
        );
        b1.push_inst(
            Instruction::Phi {
                dest: iv,
                ty: IrType::U64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), entry_lbl),
                    (Operand::Value(next_iv), body_lbl),
                ],
            },
            Span::dummy(),
        );
        b1.push_inst(
            Instruction::Cmp {
                dest: cmp,
                op: IrCmpOp::Ult,
                lhs: Operand::Value(iv),
                rhs: Operand::Const(IrConst::I64(limit)),
                ty: IrType::U64,
            },
            Span::dummy(),
        );
        b1.terminator = Terminator::CondBranch {
            cond: Operand::Value(cmp),
            true_label: body_lbl,
            false_label: exit_lbl,
        };

        let mut b2 = new_block(body_lbl);
        b2.push_inst(
            Instruction::BinOp {
                dest: btest,
                op: IrBinOp::BitTest,
                lhs: Operand::Value(mask),
                rhs: Operand::Value(iv),
                ty: IrType::U32,
            },
            Span::dummy(),
        );
        b2.push_inst(
            Instruction::Cast {
                dest: idx64,
                src: Operand::Value(iv),
                from_ty: IrType::U64,
                to_ty: IrType::I64,
            },
            Span::dummy(),
        );
        b2.push_inst(
            Instruction::BinOp {
                dest: off,
                op: IrBinOp::Shl,
                lhs: Operand::Value(idx64),
                rhs: Operand::Const(IrConst::I64(2)),
                ty: IrType::I64,
            },
            Span::dummy(),
        );
        b2.push_inst(
            Instruction::GetElementPtr {
                dest: gep,
                base: table,
                offset: Operand::Value(off),
                ty: IrType::Ptr,
            },
            Span::dummy(),
        );
        b2.push_inst(
            Instruction::Load {
                dest: ld,
                ptr: gep,
                ty: IrType::U32,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            Span::dummy(),
        );
        b2.push_inst(
            Instruction::BinOp {
                dest: xored,
                op: IrBinOp::Xor,
                lhs: Operand::Value(acc),
                rhs: Operand::Value(ld),
                ty: IrType::U32,
            },
            Span::dummy(),
        );
        b2.push_inst(
            Instruction::Select {
                dest: next_acc,
                cond: Operand::Value(btest),
                true_val: Operand::Value(xored),
                false_val: Operand::Value(acc),
                ty: IrType::U32,
            },
            Span::dummy(),
        );
        b2.push_inst(
            Instruction::BinOp {
                dest: next_iv,
                op: IrBinOp::Add,
                lhs: Operand::Value(iv),
                rhs: Operand::Const(IrConst::I64(1)),
                ty: IrType::U64,
            },
            Span::dummy(),
        );
        b2.terminator = Terminator::Branch(hdr_lbl);

        let mut b3 = new_block(exit_lbl);
        b3.terminator = Terminator::Return(Some(Operand::Value(acc)));

        func.blocks = vec![b0, b1, b2, b3];
        func
    }

    #[test]
    fn vectorizes_proven_alloca_bittest_xor_32() {
        let mut func = build_apply_map_ir(32, true);
        let cfg = CfgAnalysis::build(&func);
        let loops =
            loop_analysis::find_natural_loops(func.blocks.len(), &cfg.preds, &cfg.succs, &cfg.idom);
        assert_eq!(loops.len(), 1);
        let n = try_transform(&mut func, &loops[0], &cfg, &ModuleSymbolFacts::default());
        assert!(n > 0);
        assert!(func.blocks[1].instructions.iter().any(|i| matches!(
            i,
            Instruction::Intrinsic {
                op: IntrinsicOp::VecHorizontalXorI32x8,
                ..
            }
        )));
        assert!(matches!(func.blocks[2].terminator, Terminator::Unreachable));
    }

    #[test]
    fn rejects_unproven_param_pointer() {
        let mut func = build_apply_map_ir(32, false);
        let cfg = CfgAnalysis::build(&func);
        let loops =
            loop_analysis::find_natural_loops(func.blocks.len(), &cfg.preds, &cfg.succs, &cfg.idom);
        let n = try_transform(&mut func, &loops[0], &cfg, &ModuleSymbolFacts::default());
        assert_eq!(n, 0);
    }

    #[test]
    fn rejects_non_multiple_of_8_or_over_32_limit() {
        for bad in [12, 40] {
            let mut func = build_apply_map_ir(bad, true);
            let cfg = CfgAnalysis::build(&func);
            let loops = loop_analysis::find_natural_loops(
                func.blocks.len(),
                &cfg.preds,
                &cfg.succs,
                &cfg.idom,
            );
            let n = try_transform(&mut func, &loops[0], &cfg, &ModuleSymbolFacts::default());
            assert_eq!(n, 0, "limit {bad} must stay scalar");
        }
    }

    #[test]
    fn rejects_non_dominating_alloca_base() {
        let mut func = build_apply_map_ir(32, true);
        // Move the Alloca out of entry into a conditional sibling block that
        // does not dominate the loop header.
        let mut alloca_inst = None;
        func.blocks[0].instructions.retain(|inst| {
            if matches!(inst, Instruction::Alloca { .. }) {
                alloca_inst = Some(inst.clone());
                false
            } else {
                true
            }
        });
        let alloc = alloca_inst.expect("alloca in fixture");
        let hdr_lbl = func.blocks[1].label;
        let sibling_lbl = BlockId(99);
        let mut sibling = BasicBlock {
            label: sibling_lbl,
            instructions: vec![],
            terminator: Terminator::Branch(hdr_lbl),
            source_spans: vec![],
            source_inline_ids: vec![],
        };
        sibling.push_inst(alloc, Span::dummy());
        func.blocks[0].terminator = Terminator::CondBranch {
            cond: Operand::Const(IrConst::I8(1)),
            true_label: hdr_lbl,
            false_label: sibling_lbl,
        };
        func.blocks.push(sibling);
        let cfg = CfgAnalysis::build(&func);
        let loops =
            loop_analysis::find_natural_loops(func.blocks.len(), &cfg.preds, &cfg.succs, &cfg.idom);
        let n = try_transform(&mut func, &loops[0], &cfg, &ModuleSymbolFacts::default());
        assert_eq!(n, 0);
    }
}
