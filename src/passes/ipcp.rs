//! Interprocedural Constant Propagation (IPCP).
//!
//! This pass performs three interprocedural optimizations:
//!
//! 1. **Constant return propagation**: Identifies static functions that always
//!    return the same constant value on every return path, and replaces calls
//!    to those functions with the constant.
//!
//! 2. **Dead call elimination**: Removes calls to side-effect-free void functions
//!    (empty stubs). This eliminates references to symbols that would otherwise
//!    cause linker errors (e.g., kernel's `apply_retpolines()` stub referencing
//!    `__retpoline_sites` when CONFIG_MITIGATION_RETPOLINE is disabled).
//!
//! 3. **Constant argument propagation**: When all call sites of a defined function
//!    pass the same constant for a given parameter, replaces the `ParamRef` in the
//!    function body with a `Copy` of that constant. Subsequent optimization passes
//!    (constant folding, DCE, CFG simplification) then eliminate dead code guarded
//!    by that parameter. This is critical for the Linux kernel where static functions
//!    like `__fpu_restore_sig` receive a parameter that is always false (due to
//!    `IS_ENABLED()` checks), and the false branch contains references to undefined
//!    symbols like `convert_to_fxsr`.
//!
//! This pass runs on every iteration of the optimization pipeline. Constants
//! at call sites may only become visible after earlier passes simplify phi
//! nodes and branches (e.g., from IS_ENABLED() checks). Subsequent constant
//! folding, DCE, and CFG simplification clean up the dead code.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::reexports::{Instruction, IrConst, IrModule, Operand, Terminator};

/// Maximum nesting of compile-time evaluated calls; see
/// [`eval_const_function_at`] for why the step budget alone is not enough.
///
/// Sized from the folds this interpreter exists for, not from the budget:
/// `ackermann(3, 11)` — the canonical "constant recursion" kernel, and the
/// shape `tests/benchmark/programs/ackermann.c` and `constant_recursion.c`
/// both use — reaches an intermediate `ackermann(2, 16379)` and therefore
/// nests ~16.4k calls, so anything near that number would turn a
/// fully-folded benchmark back into a runtime loop. 65,536 leaves 4x
/// headroom over that depth without rejecting any fold that fits.
///
/// What a level costs in bytes depends on the build and on how far the body
/// was expanded before this pass, not on this cap: an unbounded 10M-deep fold
/// aborted near 700k levels (~96 bytes per level) in the build that
/// introduced the cap, while `fastbuild` measures ~264 bytes per source level
/// and reaches 98 % of the stack at the cap (see [`EVAL_STACK_BUDGET`], which
/// is what keeps the overflow impossible).
const MAX_EVAL_CALL_DEPTH: u32 = 65_536;

/// Stack bytes nested evaluation may use, measured from the outermost
/// evaluated call: the bound that actually keeps the evaluator inside the
/// 64 MiB pipeline stack.
///
/// [`MAX_EVAL_CALL_DEPTH`] counts evaluated *calls*, and no call count bounds
/// bytes: by the time this pass runs, the inliner may have expanded a
/// recursive body several levels, and each evaluated call then walks all of
/// them. Measured with Massif `--stacks=yes` on the `fastbuild` profile
/// (opt-level 1) and `chain(n) = (chain(n - 1) * 3 + n) & 0xffff`: ~264
/// bytes per source level, ~4 source levels per evaluated call, so the call
/// cap alone is reached only at ~262k levels -- with a measured peak of
/// 65,939,008 bytes, 98 % of the stack. A larger frame (another body, an
/// unoptimized build, another rustc) turns that into an aborted compile.
///
/// 48 MiB refuses at 75 % of the stack and leaves 16 MiB for the shallow
/// pipeline frames above the evaluator and the leaf calls below it. For most
/// bodies the call cap still decides first; where this budget decides (in
/// `fastbuild`, from ~190k levels of the body above), a borderline fold can
/// depend on how the compiler itself was built -- the alternative was not
/// compiling at all.
const EVAL_STACK_BUDGET: usize = 48 * 1024 * 1024;

/// Address of a fresh stack frame, for measuring stack growth.
#[inline(never)]
fn stack_marker() -> usize {
    let marker = 0u8;
    std::hint::black_box(&marker) as *const u8 as usize
}

/// Nesting state of one compile-time evaluation: the call depth and the
/// stack position of the outermost evaluated call.
#[derive(Clone, Copy)]
struct EvalDepth {
    depth: u32,
    stack_base: usize,
    stack_limit: usize,
}

impl EvalDepth {
    fn outermost(stack_limit: usize) -> Self {
        EvalDepth {
            depth: 0,
            stack_base: stack_marker(),
            stack_limit,
        }
    }

    fn nested(self) -> Self {
        EvalDepth {
            depth: self.depth + 1,
            ..self
        }
    }

    /// Either bound is reached. Stack growth is measured direction-agnostic
    /// (`abs_diff`), so no assumption about the host's stack direction enters.
    fn exhausted(self) -> bool {
        self.depth > MAX_EVAL_CALL_DEPTH
            || self.stack_base.abs_diff(stack_marker()) > self.stack_limit
    }
}

/// Run interprocedural constant propagation on the module.
///
/// Returns the number of changes made (call sites replaced, calls eliminated,
/// or parameters specialized with constants).
pub fn run(module: &mut IrModule) -> usize {
    let mut total_changes = 0;

    // Phase 0: bounded evaluation of direct constant calls. This is a
    // compile-time interpreter for side-effect-free typed IR, not a general symbolic
    // executor. It handles small recursive specializations such as
    // ackermann(3, 11) while refusing memory, inline asm, indirect calls,
    // unbounded loops, or calls with non-constant arguments.
    total_changes += evaluate_constant_calls(module);

    // Phase 1: Constant return propagation.
    // Find side-effect-free functions that always return the same constant,
    // and replace calls to them with the constant value.
    //
    // Every phase below puts what a body does in the place of a call that
    // names it.  A GNU extern-inline body is not what the library's call
    // runs (`IrFunction::body_answers_call`), so such a pair is left alone.
    let wrappers: FxHashSet<String> = module
        .functions
        .iter()
        .filter(|f| f.is_gnu_inline_def && !f.is_declaration)
        .map(|f| f.name.clone())
        .collect();
    let answered = |callee: &str, info: &crate::ir::reexports::CallInfo| {
        !(info.assume_library && wrappers.contains(callee))
    };
    let const_returns = find_constant_return_functions(module);
    if !const_returns.is_empty() {
        for func in &mut module.functions {
            if func.is_declaration {
                continue;
            }
            for block in &mut func.blocks {
                let mut i = 0;
                while i < block.instructions.len() {
                    let replace = match &block.instructions[i] {
                        Instruction::Call { func: callee, info } if answered(callee, info) => {
                            if let Some(dest) = info.dest {
                                const_returns
                                    .get(callee.as_str())
                                    .map(|const_val| (dest, *const_val))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };

                    if let Some((dest, const_val)) = replace {
                        block.instructions[i] = Instruction::Copy {
                            dest,
                            src: Operand::Const(const_val),
                        };
                        total_changes += 1;
                    }
                    i += 1;
                }
            }
        }
    }

    // Phase 2: Dead call elimination for empty void functions.
    // Remove calls to functions whose body has no side effects and returns void.
    let dead_calls = find_dead_call_functions(module);
    if !dead_calls.is_empty() {
        for func in &mut module.functions {
            if func.is_declaration {
                continue;
            }
            for block in &mut func.blocks {
                let has_spans = !block.source_spans.is_empty();
                let old_ids = std::mem::take(&mut block.source_inline_ids);
                let has_ids = !old_ids.is_empty();
                let mut new_insts = Vec::with_capacity(block.instructions.len());
                let mut new_spans = Vec::with_capacity(16);
                let mut new_ids = Vec::with_capacity(16);
                for (idx, inst) in block.instructions.drain(..).enumerate() {
                    let is_dead = match &inst {
                        Instruction::Call { func, info } => {
                            answered(func, info) && dead_calls.contains(func.as_str())
                        }
                        _ => false,
                    };
                    if !is_dead {
                        new_insts.push(inst);
                        if has_spans && idx < block.source_spans.len() {
                            new_spans.push(block.source_spans[idx]);
                        }
                        if has_ids && idx < old_ids.len() {
                            new_ids.push(old_ids[idx]);
                        }
                    } else {
                        total_changes += 1;
                    }
                }
                block.instructions = new_insts;
                if has_spans {
                    block.source_spans = new_spans;
                }
                block.source_inline_ids = new_ids;
            }
        }
    }

    // Phase 3: Constant argument propagation.
    // For each defined (non-weak) function, check if all call sites pass the same
    // constant for a given parameter. If so, replace the ParamRef with a Copy of
    // the constant, enabling subsequent passes to fold branches and eliminate dead code.
    total_changes += propagate_constant_arguments(module);

    total_changes
}

/// Evaluate direct calls whose arguments are all compile-time constants.
///
/// This intentionally works on a small, strict IR subset. Refusing a function
/// is the default: a single load, store, indirect call, volatile operation, or
/// unsupported loop shape makes evaluation return `None` and leaves the call
/// unchanged. The step budget and memo table bound compile-time work.
fn evaluate_constant_calls(module: &mut IrModule) -> usize {
    type EvalKey = (usize, Vec<crate::ir::constants::ConstHashKey>);
    let mut function_indices: FxHashMap<String, usize> = FxHashMap::default();
    for (idx, func) in module.functions.iter().enumerate() {
        if !func.is_declaration && func.is_static && !func.is_weak && !func.is_variadic {
            function_indices.insert(func.name.clone(), idx);
        }
    }
    if function_indices.is_empty() {
        return 0;
    }

    let mut replacements: Vec<(usize, usize, usize, IrConst)> = Vec::new();
    let mut memo: FxHashMap<EvalKey, Option<IrConst>> = FxHashMap::default();
    let mut active: FxHashSet<EvalKey> = FxHashSet::default();

    for (caller_idx, caller) in module.functions.iter().enumerate() {
        if caller.is_declaration {
            continue;
        }
        for (block_idx, block) in caller.blocks.iter().enumerate() {
            for (inst_idx, inst) in block.instructions.iter().enumerate() {
                let Instruction::Call { func: callee, info } = inst else {
                    continue;
                };
                let Some(dest) = info.dest else {
                    continue;
                };
                let Some(&callee_idx) = function_indices.get(callee) else {
                    continue;
                };
                if !module.functions[callee_idx].body_answers_call(info) {
                    continue;
                }
                if info
                    .args
                    .iter()
                    .any(|arg| !matches!(arg, Operand::Const(_)))
                {
                    continue;
                }
                let args: Vec<IrConst> = info
                    .args
                    .iter()
                    .filter_map(|arg| match arg {
                        Operand::Const(c) => Some(*c),
                        Operand::Value(_) => None,
                    })
                    .collect();
                if args.len() != info.args.len() {
                    continue;
                }
                let mut budget = 2_000_000u64;
                if let Some(result) = eval_const_function(
                    module,
                    &function_indices,
                    callee_idx,
                    &args,
                    &mut memo,
                    &mut active,
                    &mut budget,
                ) {
                    replacements.push((caller_idx, block_idx, inst_idx, result));
                    if std::env::var("CCC_DEBUG_IPCP_EVAL").is_ok() {
                        lccc::cli::stderr_line(format_args!(
                            "[IPCP-EVAL] {} -> {} = {:?}",
                            callee, dest.0, result
                        ));
                    }
                }
            }
        }
    }

    // Apply backwards within each block so instruction indices remain valid.
    replacements.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
    let mut changes = 0;
    for (caller_idx, block_idx, inst_idx, result) in replacements.into_iter().rev() {
        if let Some(Instruction::Call { info, .. }) = module
            .functions
            .get_mut(caller_idx)
            .and_then(|func| func.blocks.get_mut(block_idx))
            .and_then(|block| block.instructions.get(inst_idx))
        {
            if let Some(dest) = info.dest {
                module.functions[caller_idx].blocks[block_idx].instructions[inst_idx] =
                    Instruction::Copy {
                        dest,
                        src: Operand::Const(result),
                    };
                changes += 1;
            }
        }
    }
    changes
}

fn eval_const_function(
    module: &IrModule,
    function_indices: &FxHashMap<String, usize>,
    function_idx: usize,
    args: &[IrConst],
    memo: &mut FxHashMap<(usize, Vec<crate::ir::constants::ConstHashKey>), Option<IrConst>>,
    active: &mut FxHashSet<(usize, Vec<crate::ir::constants::ConstHashKey>)>,
    budget: &mut u64,
) -> Option<IrConst> {
    eval_const_function_at(
        module,
        function_indices,
        function_idx,
        args,
        memo,
        active,
        budget,
        EvalDepth::outermost(EVAL_STACK_BUDGET),
    )
}

/// Depth-bounded body of [`eval_const_function`].
///
/// The step budget bounds *work*, not *stack*: one recursion level costs a
/// single step, so a body that recurses per step (`sum(n - 1, acc + n)` with a
/// constant `n`) could reach hundreds of thousands of Rust frames before the
/// 2,000,000-step budget ran out and overflow the compiler's own stack
/// (observed: `-O2` on a 10-millisecond tail-recursive sum aborted with
/// "thread has overflowed its stack"). A depth cap turns that into the honest
/// answer both callers already handle: this call is not a compile-time
/// constant, so it stays a call. [`EVAL_STACK_BUDGET`] backs the cap with
/// the bytes it actually costs in this build.
fn eval_const_function_at(
    module: &IrModule,
    function_indices: &FxHashMap<String, usize>,
    function_idx: usize,
    args: &[IrConst],
    memo: &mut FxHashMap<(usize, Vec<crate::ir::constants::ConstHashKey>), Option<IrConst>>,
    active: &mut FxHashSet<(usize, Vec<crate::ir::constants::ConstHashKey>)>,
    budget: &mut u64,
    depth: EvalDepth,
) -> Option<IrConst> {
    if *budget == 0 || depth.exhausted() {
        return None;
    }
    let key = (function_idx, args.iter().map(|c| c.to_hash_key()).collect());
    if let Some(result) = memo.get(&key) {
        return *result;
    }
    if !active.insert(key.clone()) {
        return None;
    }
    *budget -= 1;

    let result = (|| {
        let func = module.functions.get(function_idx)?;
        // The folder's scalar evaluators do support floating operands. Never
        // use them to bypass the instruction-local FENV folding fence, including
        // recursive evaluation through an otherwise integer-only wrapper.
        if super::fp_environment_blocks_reordering(func) {
            return None;
        }
        if func.is_declaration
            || func.is_variadic
            || func.is_weak
            || func.params.len() != args.len()
        {
            return None;
        }
        let label_to_idx: FxHashMap<u32, usize> = func
            .blocks
            .iter()
            .enumerate()
            .map(|(idx, block)| (block.label.0, idx))
            .collect();
        let mut values: FxHashMap<u32, IrConst> = FxHashMap::default();
        let mut current_idx = 0usize;
        let mut predecessor: Option<u32> = None;

        loop {
            let block = func.blocks.get(current_idx)?;
            let mut first_non_phi = 0usize;
            while first_non_phi < block.instructions.len() {
                let Instruction::Phi { dest, incoming, .. } = &block.instructions[first_non_phi]
                else {
                    break;
                };
                let pred = predecessor?;
                let op = incoming
                    .iter()
                    .find(|(_, label)| label.0 == pred)
                    .map(|(op, _)| op)?;
                values.insert(dest.0, eval_const_operand(op, &values)?);
                first_non_phi += 1;
            }
            for inst in block.instructions.iter().skip(first_non_phi) {
                if *budget == 0 {
                    return None;
                }
                *budget -= 1;
                match inst {
                    // Residual allocas are harmless when mem2reg has removed
                    // every load/store use; keep them as no-ops in the pure
                    // evaluator.
                    Instruction::Alloca { .. } => {}
                    Instruction::ParamRef {
                        dest, param_idx, ..
                    } => {
                        values.insert(dest.0, *args.get(*param_idx)?);
                    }
                    Instruction::Copy { dest, src } => {
                        values.insert(dest.0, eval_const_operand(src, &values)?);
                    }
                    // Cast/UnaryOp/BinOp/Cmp are evaluated by the canonical
                    // constant-fold evaluators so that the interprocedural
                    // interpreter can never disagree with the intraprocedural
                    // folder.  The previous hand-rolled arms went through
                    // `to_i64()` and ignored the operation TYPE: a `Cmp Ne` at
                    // U16 between `Cast U32(0xFFFFFFFF)->U16` (held as
                    // I64(65535)) and `I16(-1)` (the same 16-bit pattern)
                    // evaluated 65535 != -1 and proved a branch that was
                    // never taken, so a caller was folded onto its abort path.
                    Instruction::Cast {
                        dest,
                        src,
                        from_ty,
                        to_ty,
                    } => {
                        let value = eval_const_operand(src, &values)?;
                        values.insert(
                            dest.0,
                            crate::passes::constant_fold::eval_cast_const(value, *from_ty, *to_ty)?,
                        );
                    }
                    Instruction::UnaryOp { dest, op, src, ty } => {
                        // `__builtin_constant_p` is phase-dependent; the pure
                        // evaluator must not commit to an answer for it.
                        if *op == crate::ir::reexports::IrUnaryOp::IsConstant {
                            return None;
                        }
                        let value = eval_const_operand(src, &values)?;
                        values.insert(
                            dest.0,
                            crate::passes::constant_fold::eval_unaryop_const(
                                *op, value, None, *ty,
                            )?,
                        );
                    }
                    Instruction::BinOp {
                        dest,
                        op,
                        lhs,
                        rhs,
                        ty,
                    } => {
                        let lhs = eval_const_operand(lhs, &values)?;
                        let rhs = eval_const_operand(rhs, &values)?;
                        values.insert(
                            dest.0,
                            crate::passes::constant_fold::eval_binop_const(*op, lhs, rhs, *ty)?,
                        );
                    }
                    Instruction::Cmp {
                        dest,
                        op,
                        lhs,
                        rhs,
                        ty,
                    } => {
                        let lhs = eval_const_operand(lhs, &values)?;
                        let rhs = eval_const_operand(rhs, &values)?;
                        values.insert(
                            dest.0,
                            crate::passes::constant_fold::eval_cmp_const(*op, lhs, rhs, *ty)?,
                        );
                    }
                    Instruction::Select {
                        dest,
                        cond,
                        true_val,
                        false_val,
                        ..
                    } => {
                        let cond = eval_const_operand(cond, &values)?.to_i64()?;
                        let selected = if cond != 0 { true_val } else { false_val };
                        values.insert(dest.0, eval_const_operand(selected, &values)?);
                    }
                    Instruction::Call { func: callee, info } => {
                        let callee_idx = *function_indices.get(callee)?;
                        if !module.functions.get(callee_idx)?.body_answers_call(info) {
                            return None;
                        }
                        let mut call_args = Vec::with_capacity(info.args.len());
                        for arg in &info.args {
                            call_args.push(eval_const_operand(arg, &values)?);
                        }
                        let result = eval_const_function_at(
                            module,
                            function_indices,
                            callee_idx,
                            &call_args,
                            memo,
                            active,
                            budget,
                            depth.nested(),
                        )?;
                        if let Some(dest) = info.dest {
                            values.insert(dest.0, result);
                        } else {
                            return None;
                        }
                    }
                    // Memory, address-taking, indirect calls, atomics, inline
                    // asm, and target intrinsics are intentionally not evaluated.
                    _ => return None,
                }
            }

            if *budget == 0 {
                return None;
            }
            *budget -= 1;
            match &block.terminator {
                Terminator::Return(Some(op)) => return eval_const_operand(op, &values),
                Terminator::Return(None) | Terminator::Unreachable | Terminator::Trap => {
                    return None;
                }
                Terminator::Branch(label) => {
                    predecessor = Some(block.label.0);
                    current_idx = *label_to_idx.get(&label.0)?;
                }
                Terminator::CondBranch {
                    cond,
                    true_label,
                    false_label,
                } => {
                    let cond = eval_const_operand(cond, &values)?;
                    predecessor = Some(block.label.0);
                    let label = if cond.is_nonzero() {
                        true_label
                    } else {
                        false_label
                    };
                    current_idx = *label_to_idx.get(&label.0)?;
                }
                Terminator::Switch {
                    val,
                    cases,
                    default,
                    ty,
                } => {
                    let value = eval_const_operand(val, &values)?;
                    predecessor = Some(block.label.0);
                    let label = crate::passes::cfg_simplify::constant_switch_target(
                        &value, *ty, cases, *default,
                    )?;
                    current_idx = *label_to_idx.get(&label.0)?;
                }
                Terminator::IndirectBranch { .. } => return None,
            }
        }
    })();

    active.remove(&key);
    memo.insert(key, result);
    result
}

fn eval_const_operand(op: &Operand, values: &FxHashMap<u32, IrConst>) -> Option<IrConst> {
    match op {
        Operand::Const(c) => Some(*c),
        Operand::Value(v) => values.get(&v.0).copied(),
    }
}

/// Analyze all static (internal-linkage) functions in the module and return
/// a map from function name to constant value for those that always return
/// the same constant on every path.
fn find_constant_return_functions(module: &IrModule) -> FxHashMap<String, IrConst> {
    let mut result = FxHashMap::default();

    for func in &module.functions {
        // Only analyze defined functions whose body we can see.
        // Both static and non-static functions are eligible: we're not removing
        // the function, just replacing calls within this TU with the constant.
        // Non-static (external linkage) functions still keep their definition
        // for other TUs to call. In C, having two strong definitions of the
        // same function is a linker error, so we can trust the body we see.
        if func.is_declaration {
            continue;
        }

        // Skip weak functions: they can be overridden by a strong definition
        // in another TU, so we can't trust the body we see.
        if func.is_weak {
            continue;
        }

        // Skip functions with no blocks (shouldn't happen for definitions)
        if func.blocks.is_empty() {
            continue;
        }

        // Skip variadic functions (they might have complex behavior)
        if func.is_variadic {
            continue;
        }

        // Check if the function body could have side effects.
        // We only want to replace calls to pure functions (no stores, no calls,
        // no inline asm, no atomics, etc.) that always return the same constant.
        if !is_side_effect_free(func) {
            continue;
        }

        // "The same constant on every return" is the value of the call only
        // if the call returns.  Replacing the call deletes it, and with it the
        // trap or the wait that was its purpose:
        //
        //   static int check(unsigned i, unsigned n)
        //   { if (i >= n) __builtin_trap(); return 0; }
        //
        // was folded to 0 at every call site, bounds check and all (GCC 16.2
        // and Clang 23.1.5 trap).
        if !super::ip_purity::body_always_returns(func) {
            continue;
        }

        // Collect all return values across all blocks
        let mut return_const: Option<IrConst> = None;
        let mut all_same = true;
        let mut has_return = false;

        for block in &func.blocks {
            if let Terminator::Return(Some(operand)) = &block.terminator {
                has_return = true;
                match operand {
                    Operand::Const(c) => {
                        if let Some(ref existing) = return_const {
                            if !const_equal(existing, c) {
                                all_same = false;
                                break;
                            }
                        } else {
                            return_const = Some(*c);
                        }
                    }
                    Operand::Value(_) => {
                        // Return value is computed, not a constant
                        all_same = false;
                        break;
                    }
                }
            } else if let Terminator::Return(None) = &block.terminator {
                // Void return - skip, we only care about value-returning functions
                has_return = true;
                all_same = false;
                break;
            }
            // Other terminators (Branch, CondBranch, Unreachable) don't affect this analysis
        }

        if has_return && all_same {
            if let Some(const_val) = return_const {
                result.insert(func.name.clone(), const_val);
            }
        }
    }

    result
}

/// Check if a function is pure (no observable side effects and result depends
/// only on inputs/constants). A pure function has no stores, no calls, no loads,
/// no inline asm, no atomics, etc. This is intentionally conservative: the target
/// use case is kernel config stubs that return literal constants without any
/// memory access.
fn is_side_effect_free(func: &crate::ir::reexports::IrFunction) -> bool {
    // A constant return does not make earlier FP exceptions unobservable.
    if super::fp_environment_blocks_reordering(func) {
        return false;
    }
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                // These instructions have side effects:
                Instruction::PgoCounterInc { .. }
                | Instruction::Store { .. }
                | Instruction::Call { .. }
                | Instruction::CallIndirect { .. }
                | Instruction::InlineAsm { .. }
                | Instruction::SetStaticChain { .. }
                | Instruction::InitTrampoline { .. }
                | Instruction::NonlocalGotoSave { .. }
                | Instruction::NonlocalGoto { .. }
                | Instruction::AtomicRmw { .. }
                | Instruction::AtomicInc { .. }
                | Instruction::AtomicCmpxchg { .. }
                | Instruction::AtomicStore { .. }
                | Instruction::Fence { .. }
                | Instruction::Memcpy { .. }
                | Instruction::VaStart { .. }
                | Instruction::VaEnd { .. }
                | Instruction::VaCopy { .. }
                | Instruction::DynAlloca { .. }
                | Instruction::StackSave { .. }
                | Instruction::StackRestore { .. }
                | Instruction::Intrinsic { .. }
                | Instruction::VaArg { .. }
                | Instruction::VaArgStruct { .. }
                | Instruction::SetReturnF64Second { .. }
                | Instruction::SetReturnF32Second { .. }
                | Instruction::SetReturnF128Second { .. }
                | Instruction::Load { .. }
                | Instruction::AtomicLoad { .. } => {
                    // Loads read memory that could change between calls,
                    // so functions with loads aren't truly pure.
                    return false;
                }

                // These are pure (compute a value only from inputs/constants):
                Instruction::Alloca { .. }
                | Instruction::GetStaticChain { .. }
                | Instruction::BinOp { .. }
                | Instruction::UnaryOp { .. }
                | Instruction::Cmp { .. }
                | Instruction::GetElementPtr { .. }
                | Instruction::Cast { .. }
                | Instruction::Copy { .. }
                | Instruction::GlobalAddr { .. }
                | Instruction::Phi { .. }
                | Instruction::Select { .. }
                | Instruction::LabelAddr { .. }
                | Instruction::ParamRef { .. } => {
                    // Pure: result depends only on operands, no memory access
                }

                // GetReturn* read implicit register state from a preceding Call,
                // but Call is already rejected above, so these are unreachable.
                // Classify as side-effecting for correctness if that ever changes.
                Instruction::GetReturnF64Second { .. }
                | Instruction::GetReturnF32Second { .. }
                | Instruction::GetReturnF128Second { .. } => {
                    return false;
                }
            }
        }
    }
    true
}

/// Compare two IR constants for equality using hash keys (consistent with GVN).
fn const_equal(a: &IrConst, b: &IrConst) -> bool {
    a.to_hash_key() == b.to_hash_key()
}

/// Find functions whose calls can be eliminated entirely.
///
/// A function qualifies if:
/// - It is defined (not a declaration)
/// - It is not weak (could be overridden)
/// - It is side-effect-free (no stores, calls, inline asm, etc.)
/// - It always returns (no trap, no loop)
/// - It returns void (no return value to propagate)
///
/// Calls to such functions are dead: they do nothing observable and produce
/// no value. Eliminating them removes references to their arguments, which
/// may include undefined external symbols.
fn find_dead_call_functions(module: &IrModule) -> FxHashSet<String> {
    let mut result = FxHashSet::default();

    for func in &module.functions {
        if func.is_declaration || func.is_weak || func.blocks.is_empty() {
            continue;
        }
        // Must return void
        if func.return_type != crate::common::types::IrType::Void {
            continue;
        }
        // Must be side-effect-free
        if !is_side_effect_free(func) {
            continue;
        }
        // A call that may not come back does something observable without
        // touching memory: `static void park(int stop) { if (stop) for (;;)
        // {} }` is not an empty stub.  The terminator test below rejects a
        // trap; this rejects the loop that does not end as well.
        if !super::ip_purity::body_always_returns(func) {
            continue;
        }
        // All terminators must be compatible with dead call elimination.
        // Keep both explicit traps and fail-closed Unreachable terminators
        // conservative here; only cfg_simplify's narrowly proven edge fold
        // treats an empty Unreachable successor as undefined behavior.
        let safe_to_eliminate = func.blocks.iter().all(|b| {
            match &b.terminator {
                Terminator::Return(None) => true,
                Terminator::Return(Some(_)) => false,
                Terminator::Unreachable | Terminator::Trap => false,
                // Non-return terminators (Branch, CondBranch, Switch, etc.) are fine
                _ => true,
            }
        });
        if !safe_to_eliminate {
            continue;
        }
        result.insert(func.name.clone());
    }

    result
}

/// Propagate constant arguments into function bodies.
///
/// For each defined function, collects all call sites across the module.
/// If every call site passes the same constant for a particular parameter,
/// replaces the `ParamRef` instruction for that parameter with a `Copy` of
/// the constant. This enables subsequent constant folding and DCE to
/// eliminate dead code guarded by that parameter.
///
/// This is critical for the Linux kernel where functions like `__fpu_restore_sig`
/// are too large to inline but always receive a constant argument (e.g.,
/// `ia32_fxstate = false` when CONFIG_IA32_EMULATION is disabled).
fn propagate_constant_arguments(module: &mut IrModule) -> usize {
    let wrappers: FxHashSet<&str> = module
        .functions
        .iter()
        .filter(|f| f.is_gnu_inline_def && !f.is_declaration)
        .map(|f| f.name.as_str())
        .collect();
    // Step 1: For each function name, collect the constant passed at each
    // parameter position across all call sites.
    // Maps function_name -> vec of per-param state.
    // ParamState::Unknown = no call sites seen yet
    // ParamState::Const(c) = all call sites pass constant c
    // ParamState::Varying = call sites pass different values
    let mut func_param_consts: FxHashMap<String, Vec<ParamState>> = FxHashMap::default();

    // First, identify candidate functions (static, defined, non-weak, non-variadic,
    // has ParamRef instructions). Only static functions are eligible because
    // non-static functions can be called from other translation units with
    // arbitrary argument values that we can't see.
    for func in &module.functions {
        if func.is_declaration || func.is_weak || func.blocks.is_empty() {
            continue;
        }
        if !func.is_static {
            continue;
        }
        if func.is_variadic {
            continue;
        }
        if func.params.is_empty() {
            continue;
        }
        // Check if the function has any ParamRef instructions
        let has_param_ref = func.blocks.iter().any(|b| {
            b.instructions
                .iter()
                .any(|inst| matches!(inst, Instruction::ParamRef { .. }))
        });
        if !has_param_ref {
            continue;
        }
        func_param_consts.insert(
            func.name.clone(),
            vec![ParamState::Unknown; func.params.len()],
        );
    }

    if func_param_consts.is_empty() {
        return 0;
    }

    // A local linkage name is NOT a closed caller set when it is exposed
    // through assembly, aliases, address operands, or retention/export metadata.
    // Use the same whole-module facts as callback propagation and inlining;
    // inspecting only GlobalAddr misses valid non-C entry points.
    let (value_referenced, asm_templates) = module.value_referenced_symbols();
    let asm_context = module.asm_symbol_context();
    func_param_consts.retain(|name, _| {
        !value_referenced.contains(name) && !asm_context.any_blob_references(&asm_templates, name)
    });
    if func_param_consts.is_empty() {
        return 0;
    }

    // Step 2: Scan all call sites and update per-param constant state.
    for func in &module.functions {
        if func.is_declaration {
            continue;
        }
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Call { func: callee, info } = inst {
                    // The library's call passes the body nothing.
                    if info.assume_library && wrappers.contains(callee.as_str()) {
                        continue;
                    }
                    if let Some(param_states) = func_param_consts.get_mut(callee.as_str()) {
                        for (i, arg) in info.args.iter().enumerate() {
                            if i >= param_states.len() {
                                break;
                            }
                            match arg {
                                Operand::Const(c) => match &param_states[i] {
                                    ParamState::Unknown => {
                                        param_states[i] = ParamState::Const(*c);
                                    }
                                    ParamState::Const(existing) => {
                                        if !const_equal(existing, c) {
                                            param_states[i] = ParamState::Varying;
                                        }
                                    }
                                    ParamState::Varying => {}
                                },
                                Operand::Value(_) => {
                                    param_states[i] = ParamState::Varying;
                                }
                            }
                        }
                    }
                }
                // Indirect/non-C callers were conservatively excluded by the
                // shared value-reference facts before collecting constants.
            }
        }
    }

    // Step 3: Build a map of function_name -> vec of (param_idx, constant) for
    // parameters that have a uniform constant across all call sites.
    let mut specializations: FxHashMap<String, Vec<(usize, IrConst)>> = FxHashMap::default();
    for (name, param_states) in &func_param_consts {
        let mut specs = Vec::with_capacity(16);
        for (i, state) in param_states.iter().enumerate() {
            if let ParamState::Const(c) = state {
                specs.push((i, *c));
            }
        }
        if !specs.is_empty() {
            specializations.insert(name.clone(), specs);
        }
    }

    if specializations.is_empty() {
        return 0;
    }

    // Step 4: Apply specializations by replacing ParamRef with Copy of constant.
    let mut total = 0;
    for func in &mut module.functions {
        if func.is_declaration {
            continue;
        }
        if let Some(specs) = specializations.get(&func.name) {
            for block in &mut func.blocks {
                for inst in &mut block.instructions {
                    if let Instruction::ParamRef {
                        dest, param_idx, ..
                    } = inst
                    {
                        for (spec_idx, spec_const) in specs {
                            if *param_idx == *spec_idx {
                                *inst = Instruction::Copy {
                                    dest: *dest,
                                    src: Operand::Const(*spec_const),
                                };
                                total += 1;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    total
}

/// State of a parameter across all call sites.
#[derive(Clone, Debug)]
enum ParamState {
    /// No call sites observed yet.
    Unknown,
    /// All observed call sites pass this constant.
    Const(IrConst),
    /// Different call sites pass different values (or a non-constant).
    Varying,
}

#[cfg(test)]
mod switch_eval_tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, BlockId, IrFunction, IrParam, Value};

    /// `f(x) { switch (x) { case 0: return 1; case -1: return 2; } return 3; }`
    /// over a selector of type `ty`, with `cond` (when given) guarding the
    /// switch: `if (x) switch ...; else return 4;`.
    fn module_with_switch(ty: IrType, guard: bool) -> IrModule {
        let param = IrParam {
            ty,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: vec![],
            is_f128_sse: false,
            fp_agg_class: None,
        };
        let mut f = IrFunction::new("f".into(), IrType::I32, vec![param], false);
        f.is_static = true;
        let block =
            |label: u32, instructions: Vec<Instruction>, terminator: Terminator| BasicBlock {
                label: BlockId(label),
                source_spans: vec![crate::common::source::Span::dummy(); instructions.len()],
                source_inline_ids: Vec::new(),
                instructions,
                terminator,
            };
        let ret = |v: i32| Terminator::Return(Some(Operand::Const(IrConst::I32(v))));
        let x = Operand::Value(Value(0));
        let switch = Terminator::Switch {
            val: x.clone(),
            cases: vec![(0, BlockId(1)), (-1, BlockId(2))],
            default: BlockId(3),
            ty,
        };
        let entry = vec![Instruction::ParamRef {
            dest: Value(0),
            param_idx: 0,
            ty,
        }];
        if guard {
            f.blocks.push(block(
                0,
                entry,
                Terminator::CondBranch {
                    cond: x,
                    true_label: BlockId(5),
                    false_label: BlockId(4),
                },
            ));
            f.blocks.push(block(5, vec![], switch));
        } else {
            f.blocks.push(block(0, entry, switch));
        }
        for (label, value) in [(1, 1), (2, 2), (3, 3), (4, 4)] {
            f.blocks.push(block(label, vec![], ret(value)));
        }
        f.next_value_id = 1;
        f.next_label = 6;
        let mut module = IrModule::new();
        module.functions.push(f);
        module
    }

    fn eval(module: &IrModule, arg: IrConst) -> Option<IrConst> {
        let indices: FxHashMap<String, usize> = [("f".to_string(), 0)].into_iter().collect();
        let mut memo = FxHashMap::default();
        let mut active = FxHashSet::default();
        let mut budget = 1_000u64;
        eval_const_function(
            module,
            &indices,
            0,
            &[arg],
            &mut memo,
            &mut active,
            &mut budget,
        )
    }

    /// The constant evaluator dispatches a Switch exactly as the backends
    /// do.  It used to compare `to_i64()` of the selector, so a 128-bit
    /// argument whose low half is 0 or -1 picked `case 0` or `case -1`.
    #[test]
    fn a_wide_selector_takes_the_arm_of_its_full_value() {
        let i128_module = module_with_switch(IrType::I128, false);
        assert_eq!(
            eval(&i128_module, IrConst::I128(1 << 64)),
            Some(IrConst::I32(3))
        );
        assert_eq!(eval(&i128_module, IrConst::I128(-1)), Some(IrConst::I32(2)));
        assert_eq!(eval(&i128_module, IrConst::I128(0)), Some(IrConst::I32(1)));
        let u128_module = module_with_switch(IrType::U128, false);
        assert_eq!(
            eval(&u128_module, IrConst::I128(u64::MAX as i128)),
            Some(IrConst::I32(3))
        );
        let u32_module = module_with_switch(IrType::U32, false);
        assert_eq!(eval(&u32_module, IrConst::I32(-1)), Some(IrConst::I32(2)));
    }

    /// A condition is true when any of its bits is set, not when its low
    /// 64 bits are.
    #[test]
    fn a_wide_condition_tests_every_bit() {
        let module = module_with_switch(IrType::I128, true);
        assert_eq!(eval(&module, IrConst::I128(1 << 64)), Some(IrConst::I32(3)));
        assert_eq!(eval(&module, IrConst::I128(0)), Some(IrConst::I32(4)));
    }
}

#[cfg(test)]
mod eval_depth_tests {
    use super::*;

    /// Recurse with a 256-byte frame payload until `depth` reports exhaustion;
    /// returns the level at which it did (or `max` if it never did).
    fn levels_until_exhausted(depth: EvalDepth, level: u32, max: u32) -> u32 {
        let payload = std::hint::black_box([level as u8; 256]);
        if level >= max || depth.exhausted() {
            return level;
        }
        let below = levels_until_exhausted(depth.nested(), level + 1, max);
        std::hint::black_box(payload);
        below
    }

    #[test]
    fn stack_budget_refuses_before_the_depth_cap_when_frames_are_large() {
        // A 16 KiB budget is spent by a few dozen 256-byte-payload frames,
        // long before the depth cap.
        let hit = levels_until_exhausted(EvalDepth::outermost(16 * 1024), 0, 10_000);
        assert!(hit > 0 && hit < 70, "exhausted at level {hit}");
    }

    #[test]
    fn stack_budget_is_silent_while_the_depth_cap_decides() {
        // With the real budget, 1,000 such frames (~0.3 MiB, well inside a 2 MiB test thread) are nowhere near
        // it: the walk reaches its own limit.
        let hit = levels_until_exhausted(EvalDepth::outermost(EVAL_STACK_BUDGET), 0, 1_000);
        assert_eq!(hit, 1_000);
        // And the depth cap still bounds an evaluation whose frames are free.
        let mut d = EvalDepth::outermost(usize::MAX);
        for _ in 0..=MAX_EVAL_CALL_DEPTH {
            assert!(!d.exhausted());
            d = d.nested();
        }
        assert!(d.exhausted());
    }
}

#[cfg(test)]
mod caller_exposure_tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, BlockId, CallInfo, IrFunction, IrParam, Value};

    fn module() -> IrModule {
        let mut target = IrFunction::new(
            "target".into(),
            IrType::I32,
            vec![IrParam {
                ty: IrType::I32,
                noalias: false,
                struct_size: None,
                struct_align: None,
                param_align: None,
                struct_eightbyte_classes: vec![],
                is_f128_sse: false,
                fp_agg_class: None,
            }],
            false,
        );
        target.is_static = true;
        target.next_value_id = 1;
        target.next_label = 1;
        target.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::ParamRef {
                dest: Value(0),
                param_idx: 0,
                ty: IrType::I32,
            }],
            terminator: Terminator::Return(Some(Operand::Value(Value(0)))),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        let mut caller = IrFunction::new("caller".into(), IrType::Void, vec![], false);
        caller.next_label = 1;
        caller.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::Call {
                func: "target".into(),
                info: CallInfo {
                    args: vec![Operand::Const(IrConst::I32(7))],
                    return_type: IrType::I32,
                    ..Default::default()
                },
            }],
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        let mut module = IrModule::new();
        module.functions = vec![target, caller];
        module
    }

    fn asm(template: &str, symbol: Option<&str>) -> Instruction {
        Instruction::InlineAsm {
            template: template.into(),
            outputs: vec![],
            inputs: vec![],
            clobbers: vec![],
            operand_types: vec![],
            goto_labels: vec![],
            input_symbols: symbol.map(|s| vec![Some(s.into())]).unwrap_or_default(),
            seg_overrides: vec![],
        }
    }

    #[test]
    fn closed_local_caller_still_specializes() {
        let mut module = module();
        assert_eq!(propagate_constant_arguments(&mut module), 1);
        assert!(matches!(
            module.functions[0].blocks[0].instructions[0],
            Instruction::Copy {
                src: Operand::Const(IrConst::I32(7)),
                ..
            }
        ));
    }

    #[test]
    fn opaque_callers_do_not_specialize_the_outlined_body() {
        let exposures: &[fn(&mut IrModule)] = &[
            |m| m.toplevel_asm.push(".quad target".into()),
            |m| {
                m.functions[1].blocks[0]
                    .instructions
                    .push(asm("call target", None))
            },
            |m| {
                m.functions[1].blocks[0]
                    .instructions
                    .push(asm("jmp %P0", Some("$target+8")))
            },
            |m| m.aliases.push(("alias".into(), "target".into(), false)),
            |m| {
                m.ifuncs
                    .push(("indirect".into(), "target".into(), false, None))
            },
            |m| m.constructors.push("target".into()),
            |m| m.destructors.push("target".into()),
            |m| m.functions[0].is_used = true,
            |m| {
                m.retained_functions.insert("target".into());
            },
            |m| {
                m.externally_visible_symbols.insert("target".into());
            },
            |m| {
                m.asm_labels.insert("target".into(), "asm_target".into());
            },
            |m| {
                m.symver_directives
                    .push(("target".into(), "exported@@VERSION".into()))
            },
            |m| {
                m.functions[1].blocks[0]
                    .instructions
                    .push(Instruction::GlobalAddr {
                        dest: Value(0),
                        name: "target".into(),
                    });
                m.functions[1].next_value_id = 1;
            },
        ];
        for (index, expose) in exposures.iter().enumerate() {
            let mut module = module();
            expose(&mut module);
            assert_eq!(
                propagate_constant_arguments(&mut module),
                0,
                "exposure {index}"
            );
            assert!(
                matches!(
                    module.functions[0].blocks[0].instructions[0],
                    Instruction::ParamRef { .. }
                ),
                "exposure {index}"
            );
        }
    }
}

#[cfg(test)]
mod may_not_return_tests {
    //! A call is folded away only if it comes back: a trap and a loop
    //! without end are what some functions are *for*.
    use super::*;
    use crate::ir::reexports::{BasicBlock, BlockId, CallInfo, IrFunction, Value};

    fn block(id: u32, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(id),
            instructions: vec![],
            terminator,
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        }
    }

    fn either(on_true: u32, on_false: u32) -> Terminator {
        Terminator::CondBranch {
            cond: Operand::Value(Value(0)),
            true_label: BlockId(on_true),
            false_label: BlockId(on_false),
        }
    }

    /// Whether the call to a `ty` function made of `blocks` survives the pass.
    fn call_survives(ty: IrType, blocks: Vec<BasicBlock>) -> bool {
        let mut callee = IrFunction::new("callee".into(), ty, vec![], false);
        callee.is_static = true;
        callee.blocks = blocks;
        let mut caller = IrFunction::new("caller".into(), IrType::I32, vec![], false);
        caller.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::Call {
                func: "callee".into(),
                info: CallInfo {
                    dest: Some(Value(1)),
                    return_type: ty,
                    ..CallInfo::default()
                },
            }],
            terminator: Terminator::Return(Some(Operand::Const(IrConst::I32(0)))),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        let mut module = IrModule::new();
        module.functions = vec![callee, caller];
        run(&mut module);
        module.functions[1].blocks[0]
            .instructions
            .iter()
            .any(|inst| matches!(inst, Instruction::Call { .. }))
    }

    fn zero() -> Terminator {
        Terminator::Return(Some(Operand::Const(IrConst::I32(0))))
    }

    /// The control: a stub that only returns is what the pass exists to fold.
    #[test]
    fn a_stub_that_returns_is_folded() {
        assert!(!call_survives(
            IrType::Void,
            vec![block(0, Terminator::Return(None))]
        ));
        assert!(!call_survives(IrType::I32, vec![block(0, zero())]));
        let either_way = vec![block(0, either(1, 2)), block(1, zero()), block(2, zero())];
        assert!(!call_survives(IrType::I32, either_way));
    }

    /// `if (i >= n) __builtin_trap(); return 0;` returns 0 on every return,
    /// and is not the constant 0.
    #[test]
    fn a_constant_return_behind_a_trap_is_not_the_value_of_the_call() {
        let check = vec![
            block(0, either(1, 2)),
            block(1, Terminator::Trap),
            block(2, zero()),
        ];
        assert!(call_survives(IrType::I32, check));
    }

    /// `if (stop) for (;;) {} return 0;` likewise, and its void twin is not
    /// an empty stub.
    #[test]
    fn a_function_that_may_park_keeps_its_call() {
        let park = |ret: Terminator| {
            vec![
                block(0, either(1, 2)),
                block(1, Terminator::Branch(BlockId(1))),
                block(2, ret),
            ]
        };
        assert!(call_survives(IrType::I32, park(zero())));
        assert!(call_survives(IrType::Void, park(Terminator::Return(None))));
        // A loop with an exit is not provably finite either.
        let waits = vec![
            block(0, Terminator::Branch(BlockId(1))),
            block(1, either(1, 2)),
            block(2, Terminator::Return(None)),
        ];
        assert!(call_survives(IrType::Void, waits));
    }
}
