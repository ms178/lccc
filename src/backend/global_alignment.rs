//! Data-placement policy; no instruction gains an aligned-access assumption.
use super::common::PtrDirective;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::reexports::{
    CallInfo, Instruction, IntrinsicOp, IrBinOp, IrFunction, IrGlobal, IrModule, Operand,
};

pub(super) struct DataAlignment {
    optimize_size: bool,
    wide_globals: FxHashSet<String>,
}

impl DataAlignment {
    pub(super) fn new(module: &IrModule, ptr_dir: PtrDirective, optimize_size: bool) -> Self {
        let mut wide_globals = FxHashSet::default();
        // .quad identifies x86-64 here; AArch64/RV64 use .xword/.dword.
        if !optimize_size && matches!(ptr_dir, PtrDirective::Quad) && !module.globals.is_empty() {
            wide_globals = trace_wide_globals(module);
        }
        Self {
            optimize_size,
            wide_globals,
        }
    }

    /// Keep natural and explicit ABI/layout requirements. The old automatic
    /// 16-byte policy remains the default; only traced 256-bit accesses request
    /// 32-byte placement. Do not pad custom-section tables, TLS or size builds.
    pub(super) fn effective(&self, global: &IrGlobal) -> usize {
        if self.optimize_size || global.section.is_some() || global.has_explicit_align {
            return global.align;
        }
        let minimum = if global.size >= 32
            && !global.is_thread_local
            && self.wide_globals.contains(&global.name)
        {
            32
        } else if global.size >= 16 {
            16
        } else {
            0
        };
        global.align.max(minimum)
    }
}

type Definitions<'a> = FxHashMap<u32, Vec<&'a Instruction>>;

fn definitions(function: &IrFunction) -> Definitions<'_> {
    // Emission can run after phi destruction, when one value has several
    // entry/backedge definitions. Their union affects placement only.
    let mut definitions: Definitions<'_> = FxHashMap::default();
    for inst in function.blocks.iter().flat_map(|block| &block.instructions) {
        if let Some(dest) = inst.dest() {
            definitions.entry(dest.0).or_default().push(inst);
        }
    }
    definitions
}

fn trace_roots(
    definitions: &Definitions<'_>,
    mut pending: Vec<Operand>,
    wide_globals: &mut FxHashSet<String>,
) -> FxHashSet<usize> {
    let mut params = FxHashSet::default();
    let mut seen = FxHashSet::default();
    while let Some(operand) = pending.pop() {
        let Operand::Value(value) = operand else {
            continue;
        };
        if !seen.insert(value.0) {
            continue;
        }
        let Some(sites) = definitions.get(&value.0) else {
            continue;
        };
        for instruction in sites {
            match instruction {
                Instruction::GlobalAddr { name, .. } => {
                    wide_globals.insert(name.clone());
                }
                Instruction::ParamRef {
                    param_idx,
                    ty: IrType::Ptr,
                    ..
                } => {
                    params.insert(*param_idx);
                }
                Instruction::GetElementPtr { base, .. } => pending.push(Operand::Value(*base)),
                Instruction::Copy { src, .. } | Instruction::Cast { src, .. } => pending.push(*src),
                Instruction::Phi { incoming, .. } => {
                    pending.extend(incoming.iter().map(|(op, _)| *op))
                }
                Instruction::Select {
                    true_val,
                    false_val,
                    ..
                } => pending.extend([*true_val, *false_val]),
                Instruction::BinOp {
                    op: IrBinOp::Add | IrBinOp::Sub,
                    lhs,
                    rhs,
                    ..
                } => pending.extend([*lhs, *rhs]),
                _ => {}
            }
        }
    }
    params
}

fn trace_wide_globals(module: &IrModule) -> FxHashSet<String> {
    let mut wide_globals = FxHashSet::default();
    // Construct definition maps lazily: most functions do not participate in
    // a wide access or in a call chain feeding one.
    let mut defs: Vec<Option<Definitions<'_>>> = vec![None; module.functions.len()];
    let mut required_params: Vec<FxHashSet<usize>> =
        vec![FxHashSet::default(); module.functions.len()];
    let mut pending_params = Vec::new();

    for (index, function) in module.functions.iter().enumerate() {
        let mut addresses = Vec::new();
        for inst in function.blocks.iter().flat_map(|block| &block.instructions) {
            enqueue_wide_addresses(inst, &mut addresses);
        }
        if addresses.is_empty() {
            continue;
        }
        let definitions = defs[index].get_or_insert_with(|| definitions(function));
        for param in trace_roots(definitions, addresses, &mut wide_globals) {
            if required_params[index].insert(param) {
                pending_params.push((index, param));
            }
        }
    }

    if pending_params.is_empty() {
        return wide_globals;
    }
    let mut callers: FxHashMap<&str, Vec<(usize, &CallInfo)>> = FxHashMap::default();
    for (index, function) in module.functions.iter().enumerate() {
        for inst in function.blocks.iter().flat_map(|block| &block.instructions) {
            if let Instruction::Call { func, info } = inst {
                callers
                    .entry(func.as_str())
                    .or_default()
                    .push((index, info));
            }
        }
    }

    // A wide use of a formal parameter makes the corresponding arguments of
    // direct callers placement candidates. Propagate only newly discovered
    // (function, parameter) pairs, so recursion and call cycles terminate.
    // Unresolved indirect calls and ambiguous ABI forms are intentionally not
    // guessed. Nothing here changes alias information or instruction alignment.
    while let Some((callee_index, param)) = pending_params.pop() {
        let callee = &module.functions[callee_index];
        if callee.is_variadic || callee.uses_sret {
            continue;
        }
        let Some(sites) = callers.get(callee.name.as_str()) else {
            continue;
        };
        for &(caller_index, info) in sites {
            if info.is_variadic
                || info.is_sret
                || param >= info.num_fixed_args
                || info.arg_types.get(param) != Some(&IrType::Ptr)
                || info
                    .struct_arg_sizes
                    .get(param)
                    .is_some_and(Option::is_some)
            {
                continue;
            }
            let Some(argument) = info.args.get(param).copied() else {
                continue;
            };
            let caller = &module.functions[caller_index];
            let definitions = defs[caller_index].get_or_insert_with(|| definitions(caller));
            for caller_param in trace_roots(definitions, vec![argument], &mut wide_globals) {
                if required_params[caller_index].insert(caller_param) {
                    pending_params.push((caller_index, caller_param));
                }
            }
        }
    }
    wide_globals
}

// Operand roles are explicit: a SIMD home width does not establish an access
// size, and the scalar broadcast/offset operands must not be treated as vectors.
fn enqueue_wide_addresses(inst: &Instruction, pending: &mut Vec<Operand>) {
    let Instruction::Intrinsic {
        op, args, dest_ptr, ..
    } = inst
    else {
        return;
    };
    use IntrinsicOp::*;
    match op {
        VecLoadF64x4 | VecLoadF32x8 | VecLoadI32x8 | VecLoadI64x4 | VecLoadI8x32
        | VecLoadI16x16 | LoadF64x4 | LoadI32x8 => pending.extend(args.first().copied()),
        VecStoreF64x4 | VecStoreF32x8 | VecStoreI32x8 | VecStoreI64x4 | VecStoreI8x32
        | VecStoreI16x16 | FmaF64x4 => pending.extend(args.get(1).copied()),
        FmaF64x4Hoisted => pending.extend(args.first().copied()),
        FmaF64x4SIB => pending.extend(args.iter().skip(1).take(2).copied()),
        FmaF64x4HoistedSIB | AddF64x4 | MulF64x4 | AddI32x8 => {
            pending.extend(args.iter().take(2).copied())
        }
        _ => return,
    }
    if let Some(pointer) = dest_ptr {
        pending.push(Operand::Value(*pointer));
    }
}

/// Globals in `module` whose addresses are statically guaranteed 16-byte aligned.
pub(crate) fn aligned16_globals(
    module: &IrModule,
    ptr_dir: PtrDirective,
    optimize_size: bool,
    state: &super::state::CodegenState,
) -> FxHashSet<String> {
    let alignment = DataAlignment::new(module, ptr_dir, optimize_size);
    let mut out = FxHashSet::default();
    for g in &module.globals {
        if g.is_extern
            || g.is_weak
            || g.is_common
            || g.is_thread_local
            || state.needs_got_for_addr(&g.name)
        {
            continue;
        }
        if alignment.effective(g) >= 16 {
            out.insert(g.name.clone());
        }
    }
    out
}

/// Propagate 16-byte pointer alignment and mod-16 integer offsets through `func`.
/// Handles both SSA (`Phi`) and post-`phi_eliminate` multi-def (`Copy`) IR.
pub(crate) fn compute_ptr_alignment_16(
    func: &IrFunction,
    aligned16_allocas: &FxHashSet<u32>,
    aligned16_globals: &FxHashSet<String>,
    aligned16_params: Option<&FxHashSet<usize>>,
) -> (FxHashSet<u32>, FxHashSet<u32>) {
    let mut defs: FxHashMap<u32, Vec<&Instruction>> = FxHashMap::default();
    let mut unsafe_vals: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::InlineAsm { outputs, .. } = inst {
                for (_, val, _) in outputs {
                    unsafe_vals.insert(val.0);
                }
                continue;
            }
            if let Some(dest) = inst.dest() {
                defs.entry(dest.0).or_default().push(inst);
            }
        }
    }
    for bad in &unsafe_vals {
        defs.remove(bad);
    }

    let op_mod16 = |op: &Operand, mod16: &FxHashSet<u32>| -> bool {
        match op {
            Operand::Const(c) => c.to_i64().is_some_and(|k| k.rem_euclid(16) == 0),
            Operand::Value(v) => mod16.contains(&v.0),
        }
    };
    let op_aligned16 = |op: &Operand, aligned16: &FxHashSet<u32>| -> bool {
        match op {
            Operand::Const(_) => false,
            Operand::Value(v) => aligned16.contains(&v.0),
        }
    };

    let mut mod16: FxHashSet<u32> = defs.keys().copied().collect();
    let mut aligned16: FxHashSet<u32> = defs.keys().copied().collect();

    loop {
        let mut changed = false;
        let cur_mod16 = mod16.clone();
        let cur_aligned16 = aligned16.clone();

        mod16.retain(|&vid| {
            let Some(insts) = defs.get(&vid) else {
                return false;
            };
            let ok = insts.iter().all(|inst| match inst {
                Instruction::Copy { src, .. } => op_mod16(src, &cur_mod16),
                Instruction::Cast {
                    src,
                    from_ty,
                    to_ty,
                    ..
                } => from_ty.is_integer() && to_ty.is_integer() && op_mod16(src, &cur_mod16),
                Instruction::BinOp {
                    op, lhs, rhs, ty, ..
                } if ty.is_integer() => match op {
                    IrBinOp::Add | IrBinOp::Sub | IrBinOp::Or | IrBinOp::Xor => {
                        op_mod16(lhs, &cur_mod16) && op_mod16(rhs, &cur_mod16)
                    }
                    IrBinOp::Mul => op_mod16(lhs, &cur_mod16) || op_mod16(rhs, &cur_mod16),
                    IrBinOp::Shl => {
                        op_mod16(lhs, &cur_mod16)
                            || matches!(
                                rhs,
                                Operand::Const(c)
                                    if c.to_i64().is_some_and(|s| s >= 4 && s < (ty.size() as i64) * 8)
                            )
                    }
                    IrBinOp::And => op_mod16(lhs, &cur_mod16) || op_mod16(rhs, &cur_mod16),
                    _ => false,
                },
                Instruction::Select {
                    true_val,
                    false_val,
                    ty,
                    ..
                } if ty.is_integer() => {
                    op_mod16(true_val, &cur_mod16) && op_mod16(false_val, &cur_mod16)
                }
                Instruction::Phi { incoming, ty, .. }
                    if ty.is_integer() && !incoming.is_empty() =>
                {
                    incoming.iter().all(|(op, _)| op_mod16(op, &cur_mod16))
                }
                _ => false,
            });
            if !ok {
                changed = true;
            }
            ok
        });

        aligned16.retain(|&vid| {
            let Some(insts) = defs.get(&vid) else {
                return false;
            };
            let ok = insts.iter().all(|inst| match inst {
                Instruction::Alloca { dest, .. } => aligned16_allocas.contains(&dest.0),
                Instruction::GlobalAddr { name, .. } => aligned16_globals.contains(name),
                Instruction::ParamRef {
                    param_idx,
                    ty: IrType::Ptr,
                    ..
                } => aligned16_params.is_some_and(|s| s.contains(param_idx)),
                Instruction::Copy { src, .. } => op_aligned16(src, &cur_aligned16),
                Instruction::Cast {
                    src,
                    from_ty,
                    to_ty,
                    ..
                } => {
                    matches!(from_ty, IrType::Ptr | IrType::I64 | IrType::U64)
                        && matches!(to_ty, IrType::Ptr | IrType::I64 | IrType::U64)
                        && op_aligned16(src, &cur_aligned16)
                }
                Instruction::GetElementPtr { base, offset, .. } => {
                    cur_aligned16.contains(&base.0) && cur_mod16_op(offset, &cur_mod16)
                }
                Instruction::BinOp {
                    op: op @ (IrBinOp::Add | IrBinOp::Sub),
                    lhs,
                    rhs,
                    ty,
                    ..
                } if matches!(ty, IrType::Ptr | IrType::I64 | IrType::U64) => {
                    (op_aligned16(lhs, &cur_aligned16) && op_mod16(rhs, &cur_mod16))
                        || (matches!(op, IrBinOp::Add)
                            && op_aligned16(rhs, &cur_aligned16)
                            && op_mod16(lhs, &cur_mod16))
                }
                Instruction::BinOp {
                    op: IrBinOp::And,
                    lhs,
                    rhs,
                    ty,
                    ..
                } if matches!(ty, IrType::Ptr | IrType::I64 | IrType::U64) => {
                    op_mod16(lhs, &cur_mod16) || op_mod16(rhs, &cur_mod16)
                }
                Instruction::Select {
                    true_val,
                    false_val,
                    ..
                } => {
                    op_aligned16(true_val, &cur_aligned16)
                        && op_aligned16(false_val, &cur_aligned16)
                }
                Instruction::Phi { incoming, .. } if !incoming.is_empty() => incoming
                    .iter()
                    .all(|(op, _)| op_aligned16(op, &cur_aligned16)),
                _ => false,
            });
            if !ok {
                changed = true;
            }
            ok
        });

        if !changed {
            break;
        }
    }

    // Groundedness check: ensure every surviving value is reachable from a
    // constant / leaf alignment source rather than an isolated dead cycle.
    let mut grounded_mod16: FxHashSet<u32> = FxHashSet::default();
    let mut grounded_aligned16: FxHashSet<u32> = FxHashSet::default();
    loop {
        let mut changed = false;
        for &vid in &mod16 {
            if grounded_mod16.contains(&vid) {
                continue;
            }
            let insts = &defs[&vid];
            let has_ground = insts.iter().any(|inst| match inst {
                Instruction::Copy { src, .. } | Instruction::Cast { src, .. } => {
                    op_mod16(src, &grounded_mod16)
                }
                Instruction::BinOp {
                    op: IrBinOp::Shl,
                    lhs,
                    rhs,
                    ..
                } => {
                    op_mod16(lhs, &grounded_mod16)
                        || matches!(rhs, Operand::Const(c) if c.to_i64().is_some_and(|s| s >= 4))
                }
                Instruction::BinOp {
                    op: IrBinOp::Mul | IrBinOp::And,
                    lhs,
                    rhs,
                    ..
                } => op_mod16(lhs, &grounded_mod16) || op_mod16(rhs, &grounded_mod16),
                Instruction::BinOp { lhs, rhs, .. } => {
                    op_mod16(lhs, &grounded_mod16) && op_mod16(rhs, &grounded_mod16)
                }
                Instruction::Select {
                    true_val,
                    false_val,
                    ..
                } => op_mod16(true_val, &grounded_mod16) || op_mod16(false_val, &grounded_mod16),
                Instruction::Phi { incoming, .. } => {
                    incoming.iter().any(|(op, _)| op_mod16(op, &grounded_mod16))
                }
                _ => false,
            });
            if has_ground {
                grounded_mod16.insert(vid);
                changed = true;
            }
        }
        for &vid in &aligned16 {
            if grounded_aligned16.contains(&vid) {
                continue;
            }
            let insts = &defs[&vid];
            let has_ground = insts.iter().any(|inst| match inst {
                Instruction::Alloca { .. }
                | Instruction::GlobalAddr { .. }
                | Instruction::ParamRef { .. } => true,
                Instruction::Copy { src, .. } | Instruction::Cast { src, .. } => {
                    op_aligned16(src, &grounded_aligned16)
                }
                Instruction::GetElementPtr { base, .. } => grounded_aligned16.contains(&base.0),
                Instruction::BinOp {
                    op: IrBinOp::Add | IrBinOp::Sub,
                    lhs,
                    rhs,
                    ..
                } => {
                    op_aligned16(lhs, &grounded_aligned16) || op_aligned16(rhs, &grounded_aligned16)
                }
                Instruction::BinOp {
                    op: IrBinOp::And,
                    lhs,
                    rhs,
                    ..
                } => op_mod16(lhs, &grounded_mod16) || op_mod16(rhs, &grounded_mod16),
                Instruction::Select {
                    true_val,
                    false_val,
                    ..
                } => {
                    op_aligned16(true_val, &grounded_aligned16)
                        || op_aligned16(false_val, &grounded_aligned16)
                }
                Instruction::Phi { incoming, .. } => incoming
                    .iter()
                    .any(|(op, _)| op_aligned16(op, &grounded_aligned16)),
                _ => false,
            });
            if has_ground {
                grounded_aligned16.insert(vid);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    (grounded_aligned16, grounded_mod16)
}

#[inline]
fn cur_mod16_op(op: &Operand, mod16: &FxHashSet<u32>) -> bool {
    match op {
        Operand::Const(c) => c.to_i64().is_some_and(|k| k.rem_euclid(16) == 0),
        Operand::Value(v) => mod16.contains(&v.0),
    }
}

/// For internal-linkage, non-address-taken functions in `module`, find pointer
/// parameters whose arguments are 16-byte aligned at every direct call site.
pub(crate) fn compute_aligned16_static_params(
    module: &IrModule,
    aligned16_globals: &FxHashSet<String>,
    optimize_size: bool,
) -> FxHashMap<String, FxHashSet<usize>> {
    if crate::common::types::target_is_32bit() {
        return FxHashMap::default();
    }

    let mut escaped: FxHashSet<String> = FxHashSet::default();
    escaped.extend(module.externally_visible_symbols.iter().cloned());
    escaped.extend(module.constructors.iter().cloned());
    escaped.extend(module.destructors.iter().cloned());
    for (alias, target, _) in &module.aliases {
        escaped.insert(alias.clone());
        escaped.insert(target.clone());
    }
    for (sym, resolver, _, _) in &module.ifuncs {
        escaped.insert(sym.clone());
        escaped.insert(resolver.clone());
    }
    for (sym, _) in &module.symver_directives {
        escaped.insert(sym.clone());
    }
    for g in &module.globals {
        g.init.for_each_ref(&mut |name| {
            escaped.insert(name.to_string());
        });
    }
    for f in &module.functions {
        if !f.is_static
            || f.is_declaration
            || f.is_weak
            || f.is_used
            || f.is_naked
            || f.is_variadic
            || f.uses_sret
            || f.is_gnu_inline_def
            || f.calling_convention != crate::common::types::CallingConvention::Default
        {
            escaped.insert(f.name.clone());
        }
        for block in &f.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::GlobalAddr { name, .. } => {
                        escaped.insert(name.clone());
                    }
                    Instruction::InlineAsm {
                        template,
                        input_symbols,
                        ..
                    } => {
                        for sym in input_symbols.iter().flatten() {
                            let base = sym.split('+').next().unwrap_or(sym);
                            escaped.insert(base.to_string());
                        }
                        for cand in &module.functions {
                            if template.contains(&cand.name) {
                                escaped.insert(cand.name.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if !module.toplevel_asm.is_empty() {
        for asm_str in &module.toplevel_asm {
            for f in &module.functions {
                if asm_str.contains(&f.name) {
                    escaped.insert(f.name.clone());
                }
            }
        }
    }

    let mut func_by_name: FxHashMap<&str, usize> = FxHashMap::default();
    for (i, f) in module.functions.iter().enumerate() {
        if !f.is_declaration {
            func_by_name.insert(&f.name, i);
        }
    }

    // Collect direct calls to candidate functions and verify ABI compatibility.
    let mut call_sites: Vec<Vec<(usize, &CallInfo)>> = vec![Vec::new(); module.functions.len()];
    for (caller_idx, caller) in module.functions.iter().enumerate() {
        if caller.is_declaration {
            continue;
        }
        for block in &caller.blocks {
            for inst in &block.instructions {
                if let Instruction::Call { func: callee, info } = inst {
                    if let Some(&ci) = func_by_name.get(callee.as_str()) {
                        let cf = &module.functions[ci];
                        if info.is_variadic
                            || info.is_sret
                            || info.calling_convention != cf.calling_convention
                            || info.args.len() != cf.params.len()
                        {
                            escaped.insert(cf.name.clone());
                        } else {
                            call_sites[ci].push((caller_idx, info));
                        }
                    }
                }
            }
        }
    }

    // Per-function local allocas guaranteed 16B aligned by slot_assignment.
    let func_allocas: Vec<FxHashSet<u32>> = module
        .functions
        .iter()
        .map(|f| {
            let has_dyn_alloca = f.blocks.iter().any(|b| {
                b.instructions.iter().any(|i| {
                    matches!(
                        i,
                        Instruction::DynAlloca { .. } | Instruction::StackRestore { .. }
                    )
                })
            });
            if f.is_naked
                || has_dyn_alloca
                || f.calling_convention != crate::common::types::CallingConvention::Default
            {
                return FxHashSet::default();
            }
            let param_set: FxHashSet<u32> = f.param_alloca_values.iter().map(|v| v.0).collect();
            let mut set = FxHashSet::default();
            for block in &f.blocks {
                for inst in &block.instructions {
                    if let Instruction::Alloca {
                        dest, size, align, ..
                    } = inst
                    {
                        let is_param = param_set.contains(&dest.0);
                        if !is_param
                            && *size <= i32::MAX as usize
                            && ((*align >= 16 && align.is_power_of_two())
                                || (*size >= 16 && !optimize_size))
                        {
                            set.insert(dest.0);
                        }
                    }
                }
            }
            set
        })
        .collect();

    let mut candidate_params: Vec<FxHashSet<usize>> = module
        .functions
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if escaped.contains(&f.name) || call_sites[i].is_empty() {
                return FxHashSet::default();
            }
            f.params
                .iter()
                .enumerate()
                .filter(|(_, p)| p.ty == IrType::Ptr && p.struct_size.is_none())
                .map(|(pi, _)| pi)
                .collect()
        })
        .collect();

    // Optimistic fixpoint: drop any param not proven 16B aligned at all call sites.
    loop {
        let mut func_aligned_vals: Vec<FxHashSet<u32>> = Vec::with_capacity(module.functions.len());
        for (i, f) in module.functions.iter().enumerate() {
            if f.is_declaration {
                func_aligned_vals.push(FxHashSet::default());
                continue;
            }
            let (a16, _) = compute_ptr_alignment_16(
                f,
                &func_allocas[i],
                aligned16_globals,
                Some(&candidate_params[i]),
            );
            func_aligned_vals.push(a16);
        }

        let mut changed = false;
        for (ci, sites) in call_sites.iter().enumerate() {
            if candidate_params[ci].is_empty() {
                continue;
            }
            let before = candidate_params[ci].len();
            candidate_params[ci].retain(|&pi| {
                sites.iter().all(|(caller_idx, info)| {
                    info.arg_types.get(pi) == Some(&IrType::Ptr)
                        && info.struct_arg_sizes.get(pi).copied().flatten().is_none()
                        && matches!(
                            info.args.get(pi),
                            Some(Operand::Value(v)) if func_aligned_vals[*caller_idx].contains(&v.0)
                        )
                })
            });
            if candidate_params[ci].len() != before {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut result = FxHashMap::default();
    for (i, f) in module.functions.iter().enumerate() {
        if !candidate_params[i].is_empty() {
            result.insert(f.name.clone(), std::mem::take(&mut candidate_params[i]));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::IrType;
    use crate::ir::reexports::{
        BasicBlock, BlockId, GlobalInit, IrConst, IrFunction, Terminator, Value,
    };

    // Graph-only analysis fixture: the synthetic cyclic phi deliberately tests
    // termination without requiring executable control flow or vector values.
    fn fixture(op: IntrinsicOp) -> IrModule {
        let mut module = IrModule::new();
        module.globals.push(IrGlobal {
            name: "wide".into(),
            ty: IrType::F64,
            size: 512,
            align: 8,
            init: GlobalInit::Zero,
            is_static: true,
            is_extern: false,
            is_common: false,
            section: None,
            is_weak: false,
            visibility: None,
            has_explicit_align: false,
            is_const: false,
            is_used: false,
            is_retain: false,
            is_nocommon: false,
            is_thread_local: false,
        });
        let mut function = IrFunction::new("vector_user".into(), IrType::Void, vec![], false);
        function.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            terminator: Terminator::Return(None),
            instructions: vec![
                Instruction::GlobalAddr {
                    dest: Value(0),
                    name: "wide".into(),
                },
                Instruction::GetElementPtr {
                    dest: Value(1),
                    base: Value(0),
                    offset: Operand::Const(IrConst::I64(16)),
                    ty: IrType::F64,
                },
                Instruction::Copy {
                    dest: Value(2),
                    src: Operand::Value(Value(1)),
                },
                Instruction::Phi {
                    dest: Value(3),
                    ty: IrType::Ptr,
                    incoming: vec![
                        (Operand::Value(Value(2)), BlockId(0)),
                        (Operand::Value(Value(4)), BlockId(0)),
                    ],
                },
                Instruction::BinOp {
                    dest: Value(4),
                    op: IrBinOp::Add,
                    ty: IrType::Ptr,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I64(32)),
                },
                Instruction::Intrinsic {
                    dest: Some(Value(5)),
                    op,
                    dest_ptr: None,
                    args: vec![Operand::Value(Value(3)), Operand::Const(IrConst::I64(0))],
                },
            ],
        });
        module.functions.push(function);
        module
    }

    #[test]
    fn traces_wide_access_through_gep_and_cyclic_phi_without_alignment_claim() {
        let module = fixture(IntrinsicOp::VecLoadF64x4);
        let policy = DataAlignment::new(&module, PtrDirective::Quad, false);
        assert_eq!(policy.effective(&module.globals[0]), 32);
        // A nonzero offset was deliberately retained: better placement does
        // not prove that the individual vector access is aligned.
        assert_eq!(module.globals[0].align, 8);
    }

    #[test]
    fn recognizes_all_register_vector_loads_and_args_only_store() {
        for op in [
            IntrinsicOp::VecLoadF64x4,
            IntrinsicOp::VecLoadF32x8,
            IntrinsicOp::VecLoadI32x8,
            IntrinsicOp::VecLoadI64x4,
            IntrinsicOp::VecLoadI8x32,
            IntrinsicOp::VecLoadI16x16,
        ] {
            let module = fixture(op);
            assert_eq!(
                DataAlignment::new(&module, PtrDirective::Quad, false)
                    .effective(&module.globals[0]),
                32
            );
        }
        let mut module = fixture(IntrinsicOp::VecZeroF64x4);
        if let Instruction::Intrinsic { args, .. } = module.functions[0].blocks[0]
            .instructions
            .last_mut()
            .unwrap()
        {
            args.clear();
        }
        assert_eq!(
            DataAlignment::new(&module, PtrDirective::Quad, false).effective(&module.globals[0]),
            16
        );
        module.functions[0].blocks[0]
            .instructions
            .push(Instruction::Intrinsic {
                dest: None,
                op: IntrinsicOp::VecStoreF64x4,
                dest_ptr: None,
                args: vec![
                    Operand::Value(Value(5)),
                    Operand::Value(Value(3)),
                    Operand::Const(IrConst::I64(0)),
                ],
            });
        assert_eq!(
            DataAlignment::new(&module, PtrDirective::Quad, false).effective(&module.globals[0]),
            32
        );
    }

    #[test]
    fn retains_entry_roots_after_phi_destruction() {
        let mut module = fixture(IntrinsicOp::VecLoadF64x4);
        let instructions = &mut module.functions[0].blocks[0].instructions;
        instructions[3] = Instruction::Copy {
            dest: Value(3),
            src: Operand::Value(Value(2)),
        };
        instructions.push(Instruction::Copy {
            dest: Value(3),
            src: Operand::Value(Value(4)),
        });
        assert_eq!(
            DataAlignment::new(&module, PtrDirective::Quad, false).effective(&module.globals[0]),
            32
        );
    }

    #[test]
    fn legacy_fma_roles_exclude_scalar_broadcast_and_index() {
        let pointer = |n| Operand::Value(Value(n));
        for (op, args, dest_ptr) in [
            (
                IntrinsicOp::FmaF64x4,
                vec![pointer(6), pointer(7)],
                Some(Value(3)),
            ),
            (
                IntrinsicOp::FmaF64x4Hoisted,
                vec![pointer(7)],
                Some(Value(3)),
            ),
            (
                IntrinsicOp::FmaF64x4SIB,
                vec![pointer(6), pointer(3), pointer(7), pointer(6)],
                None,
            ),
            (
                IntrinsicOp::FmaF64x4HoistedSIB,
                vec![pointer(3), pointer(7), pointer(6)],
                None,
            ),
        ] {
            let mut module = fixture(IntrinsicOp::VecZeroF64x4);
            for name in ["scalar", "source"] {
                let mut global = module.globals[0].clone();
                global.name = name.into();
                module.globals.push(global);
            }
            let instructions = &mut module.functions[0].blocks[0].instructions;
            instructions.pop();
            instructions.extend([
                Instruction::GlobalAddr {
                    dest: Value(6),
                    name: "scalar".into(),
                },
                Instruction::GlobalAddr {
                    dest: Value(7),
                    name: "source".into(),
                },
                Instruction::Intrinsic {
                    dest: None,
                    op,
                    dest_ptr,
                    args,
                },
            ]);
            let policy = DataAlignment::new(&module, PtrDirective::Quad, false);
            assert_eq!(policy.effective(&module.globals[0]), 32);
            assert_eq!(policy.effective(&module.globals[1]), 16);
            assert_eq!(policy.effective(&module.globals[2]), 32);
        }
    }

    fn call(name: &str, args: Vec<Operand>) -> Instruction {
        let count = args.len();
        Instruction::Call {
            func: name.into(),
            info: CallInfo {
                args,
                arg_types: vec![IrType::Ptr; count],
                return_type: IrType::Void,
                num_fixed_args: count,
                ..CallInfo::default()
            },
        }
    }

    fn param_chain() -> IrModule {
        let mut module = fixture(IntrinsicOp::VecLoadF64x4);
        let mut untouched = module.globals[0].clone();
        untouched.name = "untouched".into();
        module.globals.push(untouched);

        let kernel = &mut module.functions[0];
        kernel.name = "kernel".into();
        kernel.blocks[0].instructions = vec![
            Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty: IrType::Ptr,
            },
            Instruction::Intrinsic {
                dest: Some(Value(1)),
                op: IntrinsicOp::VecLoadF64x4,
                dest_ptr: None,
                args: vec![Operand::Value(Value(0)), Operand::Const(IrConst::I64(0))],
            },
        ];

        let mut relay = IrFunction::new("relay".into(), IrType::Void, vec![], false);
        relay.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            terminator: Terminator::Return(None),
            instructions: vec![
                Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                Instruction::ParamRef {
                    dest: Value(1),
                    param_idx: 1,
                    ty: IrType::Ptr,
                },
                call(
                    "kernel",
                    vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                ),
                // A call cycle must not make the worklist run forever.
                call(
                    "relay",
                    vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                ),
            ],
        });
        let mut caller = IrFunction::new("caller".into(), IrType::Void, vec![], false);
        caller.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            terminator: Terminator::Return(None),
            instructions: vec![
                Instruction::GlobalAddr {
                    dest: Value(0),
                    name: "wide".into(),
                },
                Instruction::GlobalAddr {
                    dest: Value(1),
                    name: "untouched".into(),
                },
                call(
                    "relay",
                    vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                ),
            ],
        });
        module.functions.extend([relay, caller]);
        module
    }

    #[test]
    fn traces_wide_parameter_through_direct_calls_and_cycles() {
        let module = param_chain();
        let policy = DataAlignment::new(&module, PtrDirective::Quad, false);
        assert_eq!(policy.effective(&module.globals[0]), 32);
        assert_eq!(policy.effective(&module.globals[1]), 16);
        // Placement is not an assertion that arbitrary incoming pointers or
        // individual derived accesses are aligned.
        assert_eq!(module.globals[0].align, 8);
        assert_eq!(
            DataAlignment::new(&module, PtrDirective::Quad, true).effective(&module.globals[0]),
            8
        );
        assert_eq!(
            DataAlignment::new(&module, PtrDirective::Xword, false).effective(&module.globals[0]),
            16
        );
        for protected in 0..3 {
            let mut global = module.globals[0].clone();
            match protected {
                0 => global.has_explicit_align = true,
                1 => global.section = Some(".records".into()),
                _ => global.is_thread_local = true,
            }
            assert_eq!(
                policy.effective(&global),
                if protected == 2 { 16 } else { 8 }
            );
        }
    }

    #[test]
    fn ignores_indirect_calls_and_ambiguous_argument_abis() {
        for mode in 0..9 {
            let mut module = param_chain();
            if mode == 5 {
                module.functions[1].is_variadic = true;
            } else if mode == 6 {
                module.functions[1].uses_sret = true;
            }
            let call = &mut module.functions[2].blocks[0].instructions[2];
            let Instruction::Call { info, .. } = call else {
                unreachable!();
            };
            if mode == 0 {
                let info = info.clone();
                *call = Instruction::CallIndirect {
                    func_ptr: Operand::Value(Value(7)),
                    info,
                };
            } else {
                match mode {
                    1 => info.is_variadic = true,
                    2 => info.is_sret = true,
                    3 => info.arg_types[0] = IrType::I64,
                    4 => info.struct_arg_sizes = vec![Some(32), None],
                    7 => info.args.clear(),
                    8 => info.num_fixed_args = 0,
                    _ => {}
                }
            }
            let policy = DataAlignment::new(&module, PtrDirective::Quad, false);
            assert_eq!(policy.effective(&module.globals[0]), 16, "mode {mode}");
            assert_eq!(policy.effective(&module.globals[1]), 16, "mode {mode}");
        }
    }

    #[test]
    fn narrow_other_targets_and_layout_contracts_keep_original_policy() {
        let mut module = fixture(IntrinsicOp::VecLoadF64x2);
        assert_eq!(
            DataAlignment::new(&module, PtrDirective::Quad, false).effective(&module.globals[0]),
            16
        );
        module = fixture(IntrinsicOp::VecLoadF64x4);
        for target in [PtrDirective::Long, PtrDirective::Xword, PtrDirective::Dword] {
            assert_eq!(
                DataAlignment::new(&module, target, false).effective(&module.globals[0]),
                16
            );
        }
        assert_eq!(
            DataAlignment::new(&module, PtrDirective::Quad, true).effective(&module.globals[0]),
            8
        );
        let policy = DataAlignment::new(&module, PtrDirective::Quad, false);
        let mut global = module.globals[0].clone();
        global.has_explicit_align = true;
        assert_eq!(policy.effective(&global), 8);
        global.has_explicit_align = false;
        global.section = Some(".records".into());
        assert_eq!(policy.effective(&global), 8);
        global.section = None;
        global.is_thread_local = true;
        assert_eq!(policy.effective(&global), 16);
        global.is_thread_local = false;
        global.align = 64;
        assert_eq!(policy.effective(&global), 64);
        global.size = 8;
        global.align = 8;
        assert_eq!(policy.effective(&global), 8);
    }

    #[test]
    fn compute_ptr_alignment_16_propagates_gep_and_rejects_ungrounded_cycles() {
        let mut func = IrFunction::new("f".into(), IrType::Void, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::U64,
                    size: 64,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::GlobalAddr {
                    dest: Value(2),
                    name: "aligned_buf".into(),
                },
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Shl,
                    lhs: Operand::Value(Value(99)),
                    rhs: Operand::Const(IrConst::I64(4)),
                    ty: IrType::I64,
                },
                Instruction::GetElementPtr {
                    dest: Value(4),
                    base: Value(1),
                    offset: Operand::Value(Value(3)),
                    ty: IrType::Ptr,
                },
                Instruction::GetElementPtr {
                    dest: Value(5),
                    base: Value(2),
                    offset: Operand::Const(IrConst::I64(4)),
                    ty: IrType::Ptr,
                },
                // Self-referencing phi cycle with no ground must not pass groundedness.
                Instruction::Phi {
                    dest: Value(6),
                    ty: IrType::I64,
                    incoming: vec![(Operand::Value(Value(6)), BlockId(0))],
                },
                Instruction::BinOp {
                    dest: Value(7),
                    op: IrBinOp::And,
                    lhs: Operand::Value(Value(99)),
                    rhs: Operand::Value(Value(6)),
                    ty: IrType::I64,
                },
            ],
            terminator: Terminator::Return(None),
        });
        let allocas: FxHashSet<u32> = [1].into_iter().collect();
        let globals: FxHashSet<String> = ["aligned_buf".to_string()].into_iter().collect();
        let (a16, m16) = compute_ptr_alignment_16(&func, &allocas, &globals, None);
        assert!(a16.contains(&1));
        assert!(a16.contains(&2));
        assert!(m16.contains(&3));
        assert!(a16.contains(&4));
        assert!(!a16.contains(&5));
        assert!(!m16.contains(&6));
        assert!(!a16.contains(&7));
    }

    #[test]
    fn compute_aligned16_static_params_proves_call_site_alignment_and_rejects_escaped() {
        use crate::ir::reexports::IrParam;
        let ptr_param = || IrParam {
            ty: IrType::Ptr,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: vec![],
            is_f128_sse: false,
            fp_agg_class: None,
        };
        let mut module = IrModule::new();
        module.globals.push(IrGlobal {
            name: "g16".into(),
            ty: IrType::I32,
            size: 64,
            align: 4,
            init: GlobalInit::Zero,
            is_static: true,
            is_extern: false,
            is_common: false,
            section: None,
            is_weak: false,
            visibility: None,
            has_explicit_align: false,
            is_const: false,
            is_used: false,
            is_retain: false,
            is_nocommon: false,
            is_thread_local: false,
        });

        let mut helper = IrFunction::new(
            "helper".into(),
            IrType::Void,
            vec![ptr_param(), ptr_param()],
            false,
        );
        helper.is_static = true;
        helper.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions: vec![],
            terminator: Terminator::Return(None),
        });

        let mut caller = IrFunction::new("caller".into(), IrType::Void, vec![], false);
        caller.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::I32,
                    size: 32,
                    align: 4,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::GlobalAddr {
                    dest: Value(2),
                    name: "g16".into(),
                },
                Instruction::GetElementPtr {
                    dest: Value(3),
                    base: Value(2),
                    offset: Operand::Const(IrConst::I64(4)),
                    ty: IrType::Ptr,
                },
                call(
                    "helper",
                    vec![Operand::Value(Value(1)), Operand::Value(Value(3))],
                ),
            ],
            terminator: Terminator::Return(None),
        });

        module.functions.push(helper);
        module.functions.push(caller);
        let globals: FxHashSet<String> = ["g16".to_string()].into_iter().collect();
        let params = compute_aligned16_static_params(&module, &globals, false);
        let helper_params = params.get("helper").expect("param 0 should be proven");
        assert!(helper_params.contains(&0));
        assert!(!helper_params.contains(&1));

        // Taking helper's address invalidates static param alignment.
        module.functions[1].blocks[0]
            .instructions
            .push(Instruction::GlobalAddr {
                dest: Value(4),
                name: "helper".into(),
            });
        let escaped_params = compute_aligned16_static_params(&module, &globals, false);
        assert!(!escaped_params.contains_key("helper"));
    }
}
