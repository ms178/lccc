//! X86Codegen: prologue, epilogue, parameter storage.

use super::emit::{
    HomeWrite, X86_APX_EGPRS, X86_ARG_REGS, X86_CALLEE_SAVED, X86_CALLEE_SAVED_WITH_RBP,
    X86_CALLER_SAVED, X86Codegen, collect_inline_asm_callee_saved_x86, is_xmm_reg, phys_reg_name,
};
use crate::backend::call_abi::{ParamClass, classify_params};
use crate::backend::generation::{ParamAllocaIndex, calculate_stack_space_common};
use crate::backend::liveness::{
    LiveInterval, for_each_operand_in_instruction, for_each_operand_in_terminator,
    for_each_value_use_in_instruction,
};
use crate::backend::regalloc::PhysReg;
use crate::backend::state::StackSlot;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::{AddressSpace, EightbyteClass, IrType};
use crate::ir::reexports::{
    Instruction, IntrinsicOp, IrBinOp, IrCmpOp, IrFunction, Operand, Terminator, Value,
};

/// Bind only complete x86-64 stack-by-value objects, never pointers to caller
/// objects (the by-reference classes on other ABIs). The incoming copy already
/// has parameter-object identity: stores and escaped addresses must address it,
/// not an additional private copy. Outgoing call areas grow below this frame;
/// dynamic stack realignment leaves the frame base stable. FPO offsets use the
/// same entry-RSP virtual base as every other stack-parameter access.
fn incoming_byval_homes(
    func: &IrFunction,
    classes: &[ParamClass],
    omit_fp: bool,
) -> FxHashMap<u32, StackSlot> {
    if !classes.iter().any(|class| {
        matches!(
            class,
            ParamClass::StructStack { .. } | ParamClass::LargeStructStack { .. }
        )
    }) {
        return FxHashMap::default();
    }
    let allocas: FxHashMap<_, _> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::Alloca {
                dest, size, align, ..
            } => Some((dest.0, (*size, *align))),
            _ => None,
        })
        .collect();
    // Aggregate parameters have no scalar ParamRef/homing store. Refuse
    // synthetic scalar-carrier shapes rather than aliasing their data homes
    // with an address-valued alloca.
    let scalar_refs: FxHashSet<_> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::ParamRef { param_idx, .. } => Some(*param_idx),
            _ => None,
        })
        .collect();
    let mut homes = FxHashMap::default();
    for (i, class) in classes.iter().enumerate() {
        let (ParamClass::StructStack { offset, size }
        | ParamClass::LargeStructStack { offset, size }) = *class
        else {
            continue;
        };
        let Some(param) = func.params.get(i) else {
            continue;
        };
        let Some(alloca) = func.param_alloca_values.get(i) else {
            continue;
        };
        let Some(&(alloc_size, align)) = allocas.get(&alloca.0) else {
            continue;
        };
        let abi_align = param.struct_align.unwrap_or(8).max(8);
        let (Ok(abi_align_i64), Ok(size_i64)) = (i64::try_from(abi_align), i64::try_from(size))
        else {
            continue;
        };
        if size == 0
            || param.struct_size != Some(size)
            || scalar_refs.contains(&i)
            || alloc_size > size.max(8)
            || alloc_size < size
            || !abi_align.is_power_of_two()
            || !align.max(1).is_power_of_two()
            || align > abi_align
            || offset < 0
            || offset % abi_align_i64 != 0
        {
            continue;
        }
        let Some(slot) = offset.checked_add(if omit_fp { 8 } else { 16 }) else {
            continue;
        };
        let Some(end) = slot.checked_add(size_i64) else {
            continue;
        };
        if i32::try_from(slot).is_ok() && i32::try_from(end).is_ok() {
            homes.insert(alloca.0, StackSlot(slot));
        }
    }
    homes
}

/// Find raw-wide home demand and semantic signed-I32 definitions before RA.
/// Consumer-promoted storage types must not replace the producer's signed type.
/// Copy/Phi carry whole homes, so demand propagates backwards to a fixed point;
/// explicit integer casts instead perform their own extension at consumption.
///
/// Returns three sets:
///   * `needs_sext_set`  — values whose 8-byte home must hold the canonical
///     sign-extended form (raw-wide consumers, incl. the F128 cast source);
///   * `implicit_sext_set` — the subset demanded WITHOUT an explicit widening
///     Cast. Typed Cast extends its own input at consumption, so MachInst
///     producers only need canonical wide homes for non-cast wide reads,
///     transitively through Copy/Phi. Do not add duplicate extensions to
///     cast-only IVs.
///   * `signed_i32_defs` — actual signed I32 definitions, independent of
///     consumer-widened storage types.
fn signed_i32_home_requirements(
    func: &IrFunction,
) -> (FxHashSet<u32>, FxHashSet<u32>, FxHashSet<u32>) {
    let is_64 = |t: &IrType| matches!(t, IrType::I64 | IrType::U64 | IrType::Ptr | IrType::F128);
    let mut needs_sext_set: FxHashSet<u32> = FxHashSet::default();
    let mut implicit_sext_set: FxHashSet<u32> = FxHashSet::default();
    let mut signed_i32_defs = FxHashSet::default();
    // copy_phi_srcs[dest] = list of value sources (from Copy/Phi) whose
    // 64-bit value flows into `dest`. Built in pass 1, used in pass 2.
    let mut copy_phi_srcs: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mark = |op: &Operand, set: &mut FxHashSet<u32>| {
        if let Operand::Value(v) = op {
            set.insert(v.0);
        }
    };
    for block in &func.blocks {
        for inst in &block.instructions {
            if inst.result_type() == Some(IrType::I32) {
                if let Some(dest) = inst.dest() {
                    signed_i32_defs.insert(dest.0);
                }
            }
            match inst {
                Instruction::BinOp { ty, lhs, rhs, .. } if is_64(ty) => {
                    mark(lhs, &mut needs_sext_set);
                    mark(lhs, &mut implicit_sext_set);
                    mark(rhs, &mut needs_sext_set);
                    mark(rhs, &mut implicit_sext_set);
                }
                Instruction::Cmp { ty, lhs, rhs, .. } if is_64(ty) => {
                    mark(lhs, &mut needs_sext_set);
                    mark(lhs, &mut implicit_sext_set);
                    mark(rhs, &mut needs_sext_set);
                    mark(rhs, &mut implicit_sext_set);
                }
                Instruction::Store { ty, val, .. } if is_64(ty) => {
                    mark(val, &mut needs_sext_set);
                    mark(val, &mut implicit_sext_set);
                }
                // Integer widening casts consume the low source bits and perform
                // their own typed extension, even for stack/accumulator/XMM homes.
                // They do not require a canonical wide SOURCE home. Keep the x87
                // case conservative; raw GEPs and other wide uses remain below.
                Instruction::Cast {
                    src,
                    from_ty,
                    to_ty,
                    ..
                } if matches!(from_ty, IrType::I32 | IrType::U32) && *to_ty == IrType::F128 => {
                    mark(src, &mut needs_sext_set);
                }
                Instruction::GetElementPtr { offset, .. } => {
                    mark(offset, &mut needs_sext_set);
                    mark(offset, &mut implicit_sext_set);
                }
                Instruction::Select {
                    ty,
                    true_val,
                    false_val,
                    ..
                } if is_64(ty) => {
                    mark(true_val, &mut needs_sext_set);
                    mark(true_val, &mut implicit_sext_set);
                    mark(false_val, &mut needs_sext_set);
                    mark(false_val, &mut implicit_sext_set);
                }
                Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                    for (arg, at) in info.args.iter().zip(info.arg_types.iter()) {
                        if is_64(at) {
                            mark(arg, &mut needs_sext_set);
                            mark(arg, &mut implicit_sext_set);
                        }
                    }
                }
                Instruction::AtomicRmw { ty, val, .. } if is_64(ty) => {
                    mark(val, &mut needs_sext_set);
                    mark(val, &mut implicit_sext_set);
                }
                Instruction::AtomicStore { ty, val, .. } if is_64(ty) => {
                    mark(val, &mut needs_sext_set);
                    mark(val, &mut implicit_sext_set);
                }
                // Record Copy/Phi value-flow edges for the transitive closure.
                Instruction::Copy { dest, src } => {
                    if let Operand::Value(v) = src {
                        copy_phi_srcs.entry(dest.0).or_default().push(v.0);
                    }
                }
                Instruction::Phi { dest, incoming, .. } => {
                    let e = copy_phi_srcs.entry(dest.0).or_default();
                    for (op, _) in incoming {
                        if let Operand::Value(v) = op {
                            e.push(v.0);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // Pass 1b: 64-bit consumers that live in block terminators and
    // instructions the pass-1 match missed:
    //   * Return operands of 64-bit-returning functions. Lowering now keeps
    //     width-changing pointer casts, but transformed/synthetic IR can
    //     still expose raw-wide uses. Preserve the defensive home contract.
    //   * AtomicCmpxchg expected/desired operands of 64-bit width.
    for block in &func.blocks {
        if let Terminator::Return(Some(op)) = &block.terminator {
            if is_64(&func.return_type) {
                mark(op, &mut needs_sext_set);
                mark(op, &mut implicit_sext_set);
            }
        }
        for inst in &block.instructions {
            if let Instruction::AtomicCmpxchg {
                expected,
                desired,
                ty,
                ..
            } = inst
            {
                if is_64(ty) {
                    mark(expected, &mut needs_sext_set);
                    mark(expected, &mut implicit_sext_set);
                    mark(desired, &mut needs_sext_set);
                    mark(desired, &mut implicit_sext_set);
                }
            }
        }
    }

    // Pass 2: fixed-point transitive closure over Copy/Phi sources.
    if !copy_phi_srcs.is_empty() {
        for set in [&mut needs_sext_set, &mut implicit_sext_set] {
            let mut worklist: Vec<u32> = set.iter().copied().collect();
            while let Some(vid) = worklist.pop() {
                if let Some(srcs) = copy_phi_srcs.get(&vid) {
                    for &s in srcs {
                        if set.insert(s) {
                            worklist.push(s);
                        }
                    }
                }
            }
        }
    }
    (needs_sext_set, implicit_sext_set, signed_i32_defs)
}

/// `Cast I32 -> U32` destinations whose every use is a call argument passed
/// as a 32-bit (or narrower) integer.
///
/// The cast reinterprets the low 32 bits; its only machine effect is the
/// zero-extending `movl` that makes bits 32..63 canonical for a WIDE reader.
/// A call argument has no wide reader: the SysV x86-64 ABI leaves bits 32..63
/// of a 32-bit INTEGER argument unspecified, and every callee — lccc's own
/// (`unsigned long f(unsigned x)` is `movl %edi, %eax`), GCC's and Clang's —
/// extends on its side.  `hit((u32)bs)` with `bs` already in `%edi` therefore
/// needs no `movl %edi, %edi`, which also leaves the sibling-call block a bare
/// `jmp` that the conditional-tail-call fold can absorb.
///
/// Any other use (a 64-bit consumer, a phi, a terminator, an argument of
/// another type) keeps the extension: membership demands that EVERY use be a
/// qualifying argument slot.
pub(super) fn sign_casts_read_only_as_call_args(func: &IrFunction) -> FxHashSet<u32> {
    let mut casts: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Cast {
                dest,
                from_ty: IrType::I32,
                to_ty: IrType::U32,
                ..
            } = inst
            {
                casts.insert(dest.0);
            }
        }
    }
    if casts.is_empty() {
        return casts;
    }
    // uses[v] = (every use, uses that are qualifying argument slots).
    let mut uses: FxHashMap<u32, (u32, u32)> = FxHashMap::default();
    let narrow_int = |t: &IrType| {
        matches!(
            t,
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
        )
    };
    for block in &func.blocks {
        for inst in &block.instructions {
            inst.for_each_used_value(|v| {
                if casts.contains(&v) {
                    uses.entry(v).or_default().0 += 1;
                }
            });
            if let Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } = inst {
                for (arg, ty) in info.args.iter().zip(info.arg_types.iter()) {
                    if let Operand::Value(v) = arg {
                        if casts.contains(&v.0) && narrow_int(ty) {
                            uses.entry(v.0).or_default().1 += 1;
                        }
                    }
                }
            }
        }
        block.terminator.for_each_used_value(|v| {
            if casts.contains(&v) {
                uses.entry(v).or_default().0 += 1;
            }
        });
    }
    casts.retain(|v| {
        uses.get(v)
            .is_some_and(|&(all, args)| all > 0 && all == args)
    });
    casts
}

/// A single-instruction flag producer the Cmp -> consumer flag fusion can
/// forward: a `Cmp` (its own predicate), or -- when `bit_test_flags` -- a
/// 32/64-bit `BitTest`, whose `bt` puts the bit in CF; the consumer reads it
/// as the `b` condition, so it is recorded as `Ult` (and, having no FP or
/// wide form, passes every filter that predicate faces).
fn flag_producer(inst: &Instruction, bit_test_flags: bool) -> Option<(&Value, &IrType, IrCmpOp)> {
    match inst {
        Instruction::Cmp { dest, ty, op, .. } => Some((dest, ty, *op)),
        Instruction::BinOp {
            dest,
            op: IrBinOp::BitTest,
            ty: ty @ (IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64),
            ..
        } if bit_test_flags => Some((dest, ty, IrCmpOp::Ult)),
        _ => None,
    }
}

/// Def-chain stability classification for a va_list root (see the analysis
/// in `calculate_stack_space_impl`): `true` only when the chain bottoms out
/// in an Alloca, ParamRef, Call result, or a constant — i.e. an id that can
/// never be re-derived under a different SSA name. Copy/Cast are walked
/// through (pure renames); everything else — Load, GEP, Select, Phi — can be
/// re-emitted per source mention with a fresh id and is reported unstable.
/// The walk is bounded; a cycle (phi loops) classifies unstable.
fn va_root_is_stable(func: &IrFunction, root: u32) -> bool {
    let mut cur = root;
    for _ in 0..16 {
        let mut next: Option<u32> = None;
        let mut stable = false;
        let mut decided = false;
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Alloca { dest, .. } | Instruction::ParamRef { dest, .. } => {
                        if dest.0 == cur {
                            stable = true;
                            decided = true;
                        }
                    }
                    Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                        if let Some(dest) = info.dest.as_ref() {
                            if dest.0 == cur {
                                stable = true;
                                decided = true;
                            }
                        }
                    }
                    Instruction::Copy { dest, src } | Instruction::Cast { dest, src, .. } => {
                        if dest.0 == cur {
                            match src {
                                Operand::Value(v) => next = Some(v.0),
                                Operand::Const(_) => {
                                    stable = true;
                                    decided = true;
                                }
                            }
                        }
                    }
                    // Load/GEP/Select/Phi and every other def form: the value
                    // is memory- or control-derived; a second source mention
                    // re-derives it under a fresh id. Unstable.
                    _ => {}
                }
                if decided {
                    break;
                }
            }
            if decided {
                break;
            }
        }
        if decided {
            return stable;
        }
        match next {
            Some(n) if n != cur => cur = n,
            _ => return false, // no def found (should not happen) or a cycle
        }
    }
    false
}

/// Liveness inputs for [`replay_span_home_collision`], snapshotted before
/// `cached_liveness` is moved into slot assignment. The veto runs after
/// slots are final (coalesced webs included), so it cannot borrow the moved
/// value; the snapshot clones only the pieces the veto reads. Empty when no
/// replay-family record exists or RA is disabled — the veto then fails
/// closed (every span def collides).
struct ReplayLivSnapshot {
    starts: Vec<u32>,
    segments: Vec<LiveInterval>,
    intervals: Vec<LiveInterval>,
}

/// Precomputed function-wide tables for [`replay_span_home_collision`],
/// built once per function before the compare-replay prunes.
struct ReplayCollisionTables {
    /// Every definition position of every value: value -> [(block, inst)].
    /// Multi-def phi-elimination webs contribute every Copy position and
    /// inline-asm outputs are included (`Instruction::dest` omits them).
    def_points: FxHashMap<u32, Vec<(usize, usize)>>,
    /// Assigned stack slot (frame offset) per value.
    slot_of: FxHashMap<u32, i64>,
    /// Inverse of `slot_of`: slot offset -> homed values.
    slot_members: FxHashMap<i64, Vec<u32>>,
}

/// One compare-replay read span for the home-collision veto: the operand
/// homes must survive every definition from just after `start` through
/// `end` (inclusive; `None` selects the end block's terminator point).
struct ReplayCheckSpan<'a> {
    operands: &'a [u32],
    start: (usize, usize),
    end: (usize, Option<usize>),
    /// Defs that never collide: values whose in-span definition emits no
    /// home write (skipped De Morgan Cmps/And-Or/passthru, the last Select
    /// consumer — which replays its operands before writing its home). Only
    /// defs inside a span block are excused, so a hypothetical out-of-span
    /// redefinition of an excluded value still vetoes.
    exclude_values: &'a FxHashSet<u32>,
}

/// Compare-replay home-collision veto (pr27285 class).
///
/// A replay record re-reads the Cmp's operands at every consumer position
/// (each Select; the terminator branch for select+branch mixes and De
/// Morgan splits) — backend reads with no IR operand at the read point.
/// Those reads are sound only if no definition between the Cmp and the last
/// consumer writes a home (register or stack slot) the operand lives in.
///
/// The scan-time redefinition guard covers IR redefinitions of the operand
/// ITSELF in the same block, and `operand_links` stops the allocator from
/// handing the register to an unrelated later value — but neither sees a
/// coalesced phi-web member: phi coalescing (register AND slot) deliberately
/// shares one home across overlapping live ranges, proven safe by an
/// update-window argument that only considers IR-visible reads. When a web
/// member is defined strictly between the Cmp and a later consumer
/// (pr27285: the latch value and the second Select share r8d; the Select's
/// false-arm staging overwrites the home, and the third Select's replay
/// then reads the clobbered register), the later replay reads clobbered
/// state: a loud home-freshness panic for register homes, a silent
/// wrong-operand miscompile for slot homes (slots have no freshness gate).
///
/// This veto runs post-RA/post-slots in the replay/demorgan/fp-select
/// prunes, where every home is known, and prunes the record when any
/// definition D in the span (Cmp, last consumer] writes the operand's
/// register home or slot:
/// - same-block defs strictly between the Cmp and the last consumer
///   (the last Select consumer's OWN def is excluded by the caller: it
///   replays before writing, so its write cannot affect any replay read);
/// - cross-block defs NEVER collide, by straight-line pairing: every span
///   is same-block (each Select consumer sits below the Cmp; the terminator
///   consumer closes the same block — a cross-block consumer fails the
///   scan-consistency recount and prunes before reaching here). A basic
///   block executes atomically, so each replay pairs with its OWN
///   execution's Cmp: a latch copy or web member in another block cannot
///   interleave between them on any iteration (the next block execution
///   re-runs the Cmp first, comparing exactly the redefined value). The
///   earlier loop-depth arm for these fired only false positives (golden
///   expat_xml_scan/stencil5: +6/+8 insns of materialized booleans);
/// - every candidate def must also fall inside the operand's live coverage
///   (hole-aware segments, fat intervals when segments are absent): a def
///   in a liveness hole, or one sharing only a PACKED (disjoint-lifetime)
///   slot, does not disturb the replay.
/// Staging/scratch writes need no check: on x86-64 rax/rcx are never homes,
/// call-clobbered homes are saved/restored around calls, and inline-asm
/// clobbers are excluded from allocation — definitions are the only span
/// writers of a home.
///
/// Fail-closed: any missing input (empty snapshot, no coverage for the
/// operand, a home without a sharer entry, a sharer that is never defined,
/// a cross-block span) vetoes — pruning only ever falls back to the
/// always-correct materialized-boolean path.
fn replay_span_home_collision(
    tables: &ReplayCollisionTables,
    reg_assignments: &FxHashMap<u32, PhysReg>,
    reg_sharers: &FxHashMap<u8, Vec<u32>>,
    snap: &ReplayLivSnapshot,
    func_name: &str,
    span: &ReplayCheckSpan,
) -> bool {
    let debug = std::env::var_os("CCC_DEBUG_REPLAY_PRUNE").is_some();
    let collide = |o: u32, d: u32, pos: (usize, usize), why: &str| -> bool {
        if debug {
            lccc::cli::stderr_line(format_args!(
                "[replay-prune] fn={func_name} collide: operand=v{o} sharer=v{d} def={pos:?} ({why})"
            ));
        }
        true
    };
    // Live coverage of one operand: hole-aware segments when the value has
    // any, else its fat interval (mirrors the machine_reg_busy convention).
    // `None` means unknown — the caller fails closed (every span def
    // collides).
    let coverage_of = |o: u32| -> Option<Vec<(u32, u32)>> {
        let mut cov: Vec<(u32, u32)> = snap
            .segments
            .iter()
            .filter(|s| s.value_id == o)
            .map(|s| (s.start, s.end))
            .collect();
        if cov.is_empty() {
            cov = snap
                .intervals
                .iter()
                .filter(|s| s.value_id == o)
                .map(|s| (s.start, s.end))
                .collect();
        }
        if cov.is_empty() { None } else { Some(cov) }
    };
    let point_of = |b: usize, i: usize| -> Option<u32> { snap.starts.get(b).map(|s| s + i as u32) };
    for &o in span.operands {
        // Cross-block spans are not precisely analysable (see above):
        // fail closed. All current callers pass same-block spans.
        if span.start.0 != span.end.0 {
            return collide(o, o, span.start, "cross-block span");
        }
        // Sharers of the operand's homes (register + slot). The operand
        // itself is included: an in-span redefinition of O collides (the
        // split-latch shape the scan guard cannot see).
        let mut sharers: Vec<u32> = Vec::new();
        if let Some(reg) = reg_assignments.get(&o) {
            match reg_sharers.get(&reg.0) {
                Some(m) => sharers.extend(m.iter().copied()),
                None => return collide(o, o, span.start, "home without sharer entry"),
            }
        }
        if let Some(slot) = tables.slot_of.get(&o) {
            match tables.slot_members.get(slot) {
                Some(m) => sharers.extend(m.iter().copied()),
                None => return collide(o, o, span.start, "slot without member entry"),
            }
        }
        if sharers.is_empty() {
            // No home at all: the readability prune owns this case.
            continue;
        }
        let coverage = coverage_of(o);
        for &d in &sharers {
            let Some(defs) = tables.def_points.get(&d) else {
                return collide(o, d, span.start, "sharer never defined");
            };
            for &(db, di) in defs {
                if span.exclude_values.contains(&d) && (db == span.start.0 || db == span.end.0) {
                    continue;
                }
                let covered = match (coverage.as_ref(), point_of(db, di)) {
                    (Some(cov), Some(p)) => cov.iter().any(|&(s, e)| s <= p && p <= e),
                    // Unknown coverage or unmapped point: fail closed.
                    _ => true,
                };
                if !covered {
                    continue;
                }
                // Same-block span (enforced above): only a write strictly
                // between the Cmp and the last consumer collides — a
                // cross-block def can never interleave inside one atomic
                // block execution, in any iteration.
                if db != span.start.0 {
                    continue;
                }
                if di <= span.start.1 {
                    continue;
                }
                if let Some(e) = span.end.1 {
                    if di > e {
                        continue;
                    }
                }
                return collide(o, d, (db, di), "same-block span def");
            }
        }
    }
    false
}

/// Destination selector for parameter-capture stores: the raw
/// rbp-relative slot offset, or the effective (over-aligned) base
/// pre-computed in %r11.
#[derive(Clone, Copy)]
enum CaptureDst {
    Raw(i64),
    Aligned,
}

impl X86Codegen {
    pub(super) fn calculate_stack_space_impl(&mut self, func: &IrFunction) -> i64 {
        self.aligned16_values.clear();
        self.mod16_values.clear();
        self.remat_zero_allocas.clear();
        self.masked_guard_splats = collect_masked_guard_splats(func);
        self.masked_guard_zero_splats = collect_zero_splats(func, &self.masked_guard_splats);
        // ms178 debug: dump IR per function
        if self.state.ra_config.dump_ir {
            lccc::cli::stderr_line(format_args!("===== IR for {} =====", func.name));
            lccc::cli::stderr_line(format_args!("{:#?}", func));
            lccc::cli::stderr_line(format_args!("===== end IR ====="));
        }
        // Store function pointer for indexed addressing detection; the
        // setter also bumps the per-function cache generation.
        self.set_current_function(func);
        self.blsi_fused_neg_dests.clear();
        self.blsi_fused_and_sources.clear();
        self.state.func_calling_convention = func.calling_convention;
        self.state.num_params = func.params.len();
        // The IPA-RA keep set answers for one function (set below, after
        // the caller-saved pool is final).
        self.ipa_keep = 0;
        self.ipa_keep_callees.clear();
        // The 512-bit objects that live in a register, if what was decided
        // for them still holds (`x86_zmm_homes::homes_hold`). A function for
        // which it does not is compiled without homes: its objects get stack
        // slots below, like every other object.
        self.zmm_homes.clear();
        self.state.register_homed_allocas.clear();
        if !func.zmm_homes.is_empty() {
            if crate::backend::x86_zmm_homes::homes_hold(func) {
                self.zmm_homes.extend(func.zmm_homes.iter().copied());
                self.state
                    .register_homed_allocas
                    .extend(func.zmm_homes.iter().map(|(object, _)| *object));
            } else {
                crate::passes::verify::report_dropped_decision(
                    "zmmhome",
                    &func.name,
                    "the homes do not hold; the function is compiled without them",
                );
            }
        }
        self.wide_simd_copies = func.blocks.iter().any(|block| {
            block.instructions.iter().any(|inst| {
                matches!(
                    inst,
                    Instruction::Intrinsic {
                        op: IntrinsicOp::CvtPs2Pd512
                            | IntrinsicOp::CvtEp32_2Pd512
                            | IntrinsicOp::CvtPd2Ps512
                            | IntrinsicOp::CvtPd2Ep32_512
                            | IntrinsicOp::CvttPd2Ep32_512
                            | IntrinsicOp::Zext128to512
                            | IntrinsicOp::Cast128to512
                            | IntrinsicOp::Cast256to512,
                        ..
                    }
                )
            })
        });

        // Same-block div/rem pair fusion table (one divq/divl serves a
        // URem+UDiv couple with identical operands). Constant-RHS pairs
        // never fuse (compute_i686_divrem_pairs excludes them
        // unconditionally): the magic-number path may claim them, and the
        // RA model must stay exact. The X86_64 target pairs 64-bit ops in
        // addition to the 32-bit classes.
        let pairs = crate::backend::regalloc::compute_i686_divrem_pairs_with_config(
            func,
            crate::backend::regalloc::DivRemTarget::X86_64,
            &self.state.ra_config,
        );
        self.divrem_tail_dests = pairs.tail_dests;
        self.divrem_head_partners = pairs.head_partners;
        self.divrem_broken_tails.clear();

        // Analyze IVSR patterns for Phase 9b indexed addressing optimization
        self.analyze_ivsr_pointers(func);

        // Track variadic function info
        self.is_variadic = func.is_variadic;
        if func.is_variadic {
            // Dead-save elimination (GCC's `sum_int`/`sum_dbl` behavior): the
            // register save area only needs to preserve a class (GP / SSE) if
            // some va_arg in THIS body actually reads it, or the va_list
            // escapes to a callee that may read any class. This skips all 8
            // 16-byte XMM saves in integer-only varargs (printf/printk
            // wrappers that never re-consume FP), and the 6 GP saves in
            // FP-only varargs.
            let (mut needs_gp, mut needs_fp) = (false, false);
            // va_list-aliased values (VaStart root + every va_copy src/dest),
            // closed transitively over Copy so `va_list ap2 = ap; f(ap2)` is
            // still detected as an escape. The raw seed values are kept for
            // the stability classification below.
            let mut seeds: Vec<Value> = Vec::new();
            let mut va_ids: FxHashSet<u32> = FxHashSet::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    match inst {
                        Instruction::VaStart { va_list_ptr } => {
                            va_ids.insert(va_list_ptr.0);
                            seeds.push(*va_list_ptr);
                        }
                        Instruction::VaCopy { dest_ptr, src_ptr } => {
                            va_ids.insert(dest_ptr.0);
                            va_ids.insert(src_ptr.0);
                            seeds.push(*dest_ptr);
                            seeds.push(*src_ptr);
                        }
                        Instruction::VaArg { result_ty, .. } => {
                            if result_ty.is_128bit() || !result_ty.is_float() {
                                needs_gp = true;
                            } else if !result_ty.is_long_double() {
                                // F32/F64 (SSE class). long double is MEMORY.
                                needs_fp = true;
                            }
                        }
                        Instruction::VaArgStruct {
                            eightbyte_classes, ..
                        } => {
                            for c in eightbyte_classes {
                                match c {
                                    EightbyteClass::Integer | EightbyteClass::NoClass => {
                                        needs_gp = true
                                    }
                                    EightbyteClass::Sse | EightbyteClass::SseUp => needs_fp = true,
                                    // Read from the overflow area only.
                                    EightbyteClass::Memory => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            // Alias closure: optimization can represent a source-level
            // `cond ? &ap : NULL` as Select, and CFG form uses Phi.  A pointer
            // derived from the va_list root by any of these value-only forms
            // still exposes the register-save area to a callee.  Tracking only
            // Copy made FP-save elimination phase-order dependent: if-conversion
            // changed the escaping `&ap` into a Select, all XMM saves vanished,
            // and a callee's `va_arg(double)` read uninitialized stack bytes.
            let mut changed = true;
            while changed {
                changed = false;
                for block in &func.blocks {
                    for inst in &block.instructions {
                        let (dest, aliases_va_list) = match inst {
                            Instruction::Copy {
                                dest,
                                src: Operand::Value(src),
                            }
                            | Instruction::Cast {
                                dest,
                                src: Operand::Value(src),
                                ..
                            } => (*dest, va_ids.contains(&src.0)),
                            Instruction::GetElementPtr { dest, base, .. } => {
                                (*dest, va_ids.contains(&base.0))
                            }
                            Instruction::Select {
                                dest,
                                true_val,
                                false_val,
                                ..
                            } => (
                                *dest,
                                [true_val, false_val].iter().any(|op| {
                                    matches!(op, Operand::Value(v) if va_ids.contains(&v.0))
                                }),
                            ),
                            Instruction::Phi { dest, incoming, .. } => (
                                *dest,
                                incoming.iter().any(|(op, _)| {
                                    matches!(op, Operand::Value(v) if va_ids.contains(&v.0))
                                }),
                            ),
                            _ => continue,
                        };
                        if aliases_va_list && va_ids.insert(dest.0) {
                            changed = true;
                        }
                    }
                }
            }
            // A va_list rooted in static storage, or whose address is stored
            // anywhere, escapes without appearing as a call argument. Global
            // `va_start(gap, ...)` followed by `bar()` is a canonical GCC
            // torture shape: bar reads gap and may consume both GP and SSE
            // classes. Preserve the complete register-save area.
            for block in &func.blocks {
                for inst in &block.instructions {
                    let escapes = match inst {
                        Instruction::GlobalAddr { dest, .. } => va_ids.contains(&dest.0),
                        Instruction::Store {
                            val: Operand::Value(value),
                            ..
                        } => va_ids.contains(&value.0),
                        _ => false,
                    };
                    if escapes {
                        needs_gp = true;
                        needs_fp = true;
                    }
                }
            }

            // Escape: any call argument that references a va_list value.
            for block in &func.blocks {
                for inst in &block.instructions {
                    let info = match inst {
                        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                            info
                        }
                        _ => continue,
                    };
                    for arg in &info.args {
                        if let Operand::Value(v) = arg {
                            if va_ids.contains(&v.0) {
                                needs_gp = true;
                                needs_fp = true;
                                break;
                            }
                        }
                    }
                }
            }
            // Fail-closed root classification. The value-alias closure can
            // only see SAME-ID aliases; a va_list whose address arrives
            // through memory (a Load — gcc.c-torture va-arg-21's
            // `va_list *ap_array[]` keeps the pointer in an array element, so
            // every textual mention re-loads it under a fresh SSA id) or
            // through address arithmetic (a GEP — `va_list a[2]`'s `a[0]`
            // re-emits the GEP per mention) can hand the SAME va_list to a
            // callee under an id the closure never matches, hiding the
            // escape. The dead-save elimination would then skip the
            // register-save prologue and the callee's va_arg reads
            // uninitialized save-area bytes (observed: "hello (null)").
            //
            // A root is *stable* only when its def chain bottoms out in an
            // Alloca (the canonical local `va_list ap;`, where every mention
            // decays to the alloca's own id), a ParamRef, a fresh Call
            // result (unaliased until stored, which the store-escape rule
            // above already catches), or a constant. Copy/Cast are walked
            // through. Every other root — Load, GEP, Select, Phi, unknown —
            // conservatively requires BOTH save classes. This costs nothing
            // on the canonical shapes (the dead-save optimization's measured
            // corpus is local-va_list printf wrappers) and closes the whole
            // re-load blind spot at once. Kill switch for bisection:
            // CCC_NO_VA_ROOT_GUARD=1 restores the pre-guard analysis.
            if !self.state.ra_config.no_va_root_guard
                && seeds.iter().any(|s| !va_root_is_stable(func, s.0))
            {
                needs_gp = true;
                needs_fp = true;
            }
            self.vararg_gp_save = needs_gp;
            self.vararg_fp_save = needs_fp;
            if self.state.ra_config.debug_vararg {
                lccc::cli::stderr_line(format_args!(
                    "debug vararg {}: gp={} fp={} stable={} va_ids={:?}",
                    func.name,
                    needs_gp,
                    needs_fp,
                    seeds.iter().all(|s| va_root_is_stable(func, s.0)),
                    va_ids
                ));
            }
        }
        // Count named params using the shared ABI classification, so this
        // stays in sync with classify_call_args (caller side) automatically.
        //
        // NOTE (SysV x86-64 sret): for functions returning a MEMORY-class
        // struct the IR already carries the hidden return pointer as an
        // extra leading parameter, so the classification's GP count includes
        // the sret slot — gp_offset and the register-save gp_start derived
        // below are correct as-is. Do NOT add another +1 here (verified:
        // stress abi fn3 `union A3 fn3(long, float, uchar, A3, ull, A3, ...)`
        // expects gp_offset = 32 = sret(rdi) + a0(rsi) + a3(rdx) + a5(rcx)).
        {
            let mut config = self.call_abi_config_impl();
            config.microsoft_x64 =
                func.calling_convention == crate::common::types::CallingConvention::MicrosoftX64;
            let classification = crate::backend::call_abi::classify_params_full(func, &config);
            let mut named_gp = 0usize;
            let mut named_fp = 0usize;
            for class in &classification.classes {
                named_gp += class.gp_reg_count();
                named_fp += class.fp_reg_count();
            }
            if !self.state.ra_config.no_incoming_byval_home {
                self.state.incoming_byval_slots = incoming_byval_homes(
                    func,
                    &classification.classes,
                    self.state.omit_frame_pointer,
                );
            }
            self.num_named_int_params = named_gp;
            self.num_named_fp_params = named_fp;
            self.num_named_stack_bytes =
                crate::backend::call_abi::named_params_stack_bytes(&classification.classes);
        }

        // Run register allocator BEFORE stack space computation so we can
        // skip allocating stack slots for values assigned to registers.
        let mut asm_clobbered_regs: Vec<PhysReg> = Vec::new();
        collect_inline_asm_callee_saved_x86(func, &mut asm_clobbered_regs);
        if !self.state.omit_frame_pointer {
            // %rbp is the frame pointer here, in no pool and saved by the
            // frame itself (a statement that takes it was refused).
            asm_clobbered_regs.retain(|&reg| reg != PhysReg(6));
        }
        let callee_base: &[PhysReg] = if self.state.omit_frame_pointer {
            &X86_CALLEE_SAVED_WITH_RBP
        } else {
            &X86_CALLEE_SAVED
        };
        let mut available_regs =
            crate::backend::generation::filter_available_regs(callee_base, &asm_clobbered_regs);
        // A GNU non-local goto bypasses this nested function's epilogue, so a
        // value assigned to rbx/r12..r15 would overwrite the parent's live
        // callee-saved value permanently. Keep this rare function class out of
        // the callee-saved pool; caller-saved homes and slots remain valid.
        //
        // __builtin_longjmp is the same class (torture execute/pr84521.c):
        // the `jmp *%rdx` abandons the epilogue restores, so any value the
        // function homed in a callee-saved register (e.g. its own buf
        // parameter spilled to %rbx) permanently corrupts the setjmp caller's
        // register. Only the longjmp-carrying function needs this: the setjmp
        // side returns normally and keeps the standard ABI contract.
        let has_nonlocal_goto = func.blocks.iter().any(|block| {
            block
                .instructions
                .iter()
                .any(|inst| matches!(inst, Instruction::NonlocalGoto { .. }))
        });
        let has_longjmp = func.blocks.iter().any(|block| {
            block.instructions.iter().any(|inst| {
                matches!(
                    inst,
                    Instruction::Intrinsic {
                        op: IntrinsicOp::BuiltinLongjmp,
                        ..
                    }
                )
            })
        });
        if has_nonlocal_goto || has_longjmp {
            available_regs.clear();
        }

        let mut caller_saved_regs = X86_CALLER_SAVED.to_vec();
        // Extra GPRs r16–r31 are caller-saved in the APX SysV extension.
        // Only add them when the TU asked for APX — otherwise the encodings
        // are #UD on the host (Raptor Lake, i7-14700KF, Zen 5, …).
        if self.apx_enabled {
            caller_saved_regs.extend_from_slice(&X86_APX_EGPRS);
        }
        let mut has_calls = false;
        // Shared with the allocator's wide-hazard wave so the two can never
        // disagree about which bodies withdraw r8/r9/rdi/rsi.
        let has_i128_ops = crate::backend::regalloc::x86_body_has_i128_ops(func);
        // has_gep / has_select were historically consumed here to steer
        // %rdx scratch selection; `emit_save_acc_impl` now switches to %r11
        // dynamically (checking actual %rdx homes) and the Select emitter
        // never touched %rdx, so both flags are dead — kept out of the scan.
        let mut has_switch = false; // Switch → jump tables use rdx
        for block in &func.blocks {
            for inst in &block.instructions {
                match inst {
                    Instruction::Call { func: name, info } => {
                        // Fixed-size memcpy/memset expanded inline are not
                        // calls: no stack-alignment obligation, no frame pad
                        // (`aligned_frame_size_impl`), red zone stays usable.
                        // The same two predicates gate the expansion itself
                        // (generation.rs) and the parameter-home policy
                        // (regalloc.rs), so the three can never disagree.
                        let inline_expanded =
                            crate::backend::generation::inline_memcpy_len(name, info).is_some()
                                || crate::backend::generation::x86_inline_memset_len(name, info)
                                    .is_some();
                        if !inline_expanded {
                            has_calls = true;
                        }
                    }
                    Instruction::CallIndirect { .. } => {
                        has_calls = true;
                    }
                    // A dynamic-model TLS access executes a real `call` to its
                    // TLS descriptor (globals.rs): the call site needs the
                    // 16-byte alignment and the pushed return address would
                    // land in a red zone. Registers are preserved, so this is
                    // a frame fact only, not a register-allocation call point.
                    Instruction::GlobalAddr { name, .. }
                        if self.state.tls_symbols.contains(name)
                            && self.state.tls_model(name).is_dynamic() =>
                    {
                        has_calls = true;
                    }
                    Instruction::AtomicLoad { ty, .. }
                    | Instruction::AtomicStore { ty, .. }
                    | Instruction::AtomicRmw { ty, .. }
                    | Instruction::AtomicCmpxchg { ty, .. } => {
                        if matches!(ty, IrType::I128 | IrType::U128) {
                            // Every 16-byte atomic lowering can call into
                            // libatomic (store/load/RMW always; compare-
                            // exchange without the CMPXCHG16B permission), so
                            // the function is not a leaf and owes the 16-byte
                            // call alignment: the frame-less path must take
                            // its 8-byte pad, or the `call` runs with
                            // RSP ≡ 8 (mod 16) and an aligned SSE spill inside
                            // libatomic faults.  Marking it for the inline
                            // cmpxchg16b case too costs at most 8 bytes of
                            // stack in a rare leaf and cannot be wrong.
                            has_calls = true;
                        }
                    }
                    _ => {}
                }
            }
            if matches!(block.terminator, Terminator::Switch { .. }) {
                has_switch = true;
            }
        }
        self.func_has_calls = has_calls;
        self.func_has_non_tail_calls = has_calls && !self.every_call_is_sibling(func, has_i128_ops);
        // r10: use call *%rax instead of call *%r10 (frees r10 for non-call-spanning).
        // Exception: indirect branch thunks still use r10 (rare).
        if has_i128_ops {
            caller_saved_regs.retain(|r| r.0 != 12 && r.0 != 13 && r.0 != 14 && r.0 != 15);
            // r8, r9, rdi, rsi
        }
        // Fixed-scratch model (shared with the regalloc parameter-home gate,
        // `regalloc::x86_inst_fixed_scratch`): rdx (PhysReg 16) is available
        // as caller-saved only when no instruction implicitly clobbers it —
        // division (rdx:rax), i128 ops (rax:rdx pair), switch jump tables
        // (rdx as dispatch), cmpxchg-loop RMWs / cmpxchg / atomic stores,
        // F128 stores, fixed-scratch intrinsics (rdtsc/rdtscp, the
        // __builtin_apply family, __builtin_longjmp). rdi (PhysReg 14)
        // leaves the pool when rdtscp or a 128-bit atomic is present
        // (libatomic argument staging). For clobber-CONTAINING (non-wide)
        // bodies the RA's Phase-2x64 wave additionally admits rdx per-value
        // at clobber-free live ranges (regalloc.rs; CCC_NO_RDX_HAZARD
        // restores this whole-function exclusion for A/B). GEP indirect
        // stores stage the accumulator through %r11 whenever any value is
        // actually %rdx-homed (`emit_save_acc_impl`, dynamic).
        let fixed = crate::backend::regalloc::x86_body_fixed_scratch(func);
        if fixed.rdi {
            caller_saved_regs.retain(|r| r.0 != 14);
        }
        if !fixed.rdx && !has_i128_ops && !has_switch {
            caller_saved_regs.push(PhysReg(16)); // rdx
        }

        // Un-modeled emitter writes to the IPA-RA keep candidates. These
        // registers are written RAW (outside the allocator's model) at points
        // the IR scan cannot see, so a value homed in them -- including a
        // call-spanning value the IPA fill would place there -- is silently
        // destroyed. Exclude them from the caller-saved pool (and hence from
        // the keep set and the IPA fill's register list) exactly where the
        // hazard exists. This mirrors the allocator's own
        // `reserve_static_chain_reg` for %r10, which protects the allocator's
        // pools but NOT the IPA fill (it places tenants straight from
        // `ipa_regs`, built from this pool).
        //
        // %r10 (PhysReg 11): `SetStaticChain` writes the nested-function
        // static chain into %r10 immediately before a chain call (the
        // gcc.c-torture 920501-7.c miscompile), and `RestoreApplyResult`
        // stages its block pointer through %r10.
        //
        // %r11 (PhysReg 10): `emit_save_acc_impl` stages the accumulator
        // through %r11 at far-slot memory accesses whenever any value is
        // %rdx-homed. %rdx is homeable in every non-i128 body -- the
        // whole-function caller-saved pool when the body has no rdx-fixed-
        // scratch op, and the position-aware Phase-2x64 wave (per-value,
        // clobber-filtered) otherwise -- and the far-slot path is reachable
        // whenever the body has a memory access; reserve %r11 whenever both
        // hold.
        let reserves_r10 = crate::backend::stack_layout::func_sets_static_chain(func)
            || func.blocks.iter().any(|b| {
                b.instructions.iter().any(|i| {
                    matches!(
                        i,
                        Instruction::Intrinsic {
                            op: IntrinsicOp::RestoreApplyResult,
                            ..
                        }
                    )
                })
            });
        if reserves_r10 {
            caller_saved_regs.retain(|r| r.0 != 11); // r10
        }
        let save_acc_r11_hazard = !has_i128_ops
            && func.blocks.iter().any(|b| {
                b.instructions.iter().any(|i| {
                    matches!(
                        i,
                        Instruction::Load { .. }
                            | Instruction::Store { .. }
                            | Instruction::AtomicLoad { .. }
                            | Instruction::AtomicStore { .. }
                            | Instruction::AtomicRmw { .. }
                            | Instruction::AtomicCmpxchg { .. }
                    )
                })
            });
        if save_acc_r11_hazard {
            caller_saved_regs.retain(|r| r.0 != 10); // r11
        }

        // Interprocedural register allocation (`ipa_ra`): caller-saved
        // registers that survive EVERY call this function makes (each call
        // point is a direct call of the restricted shape to a local callee
        // whose emitted text never writes them) are call-preserved here at
        // no save/restore cost. They stay in both pools exactly as before --
        // every phase decides as it always did -- and the allocator's final
        // IPA fill gives the ones no phase used to slotted call-spanning
        // values or to a callee-saved register's holders (one push/pop pair
        // less each). Computed from the final caller-saved pool, so every
        // whole-function exclusion above (i128 pairs, rdtscp/libatomic rdi)
        // already applies.
        let (ipa_keep, ipa_callees) =
            if has_calls && !has_nonlocal_goto && !has_longjmp && !self.state.disable_regalloc {
                self.ipa
                    .keep_set(func, super::ipa_ra::pool_families(&caller_saved_regs))
            } else {
                (0, Vec::new())
            };
        let ipa_keep_regs: Vec<PhysReg> = super::ipa_ra::KEEP_PHYS
            .iter()
            .filter(|(fam, _)| ipa_keep & fam != 0)
            .map(|&(_, id)| PhysReg(id))
            .collect();
        self.ipa_keep_callees = ipa_callees;

        // For a leaf, ParamRefs are eligible for caller-saved homes. Prefer
        // their incoming ABI registers in argument order so the common case
        // needs no entry copy at all (rdi->rdi, rsi->rsi, rdx->rdx). RCX
        // remains reserved scratch; remaining homes follow ABI order and the
        // ordered parallel-copy emitter handles overlaps such as rcx->r8
        // while a later argument still arrives in r8. Leaves only: with real
        // calls the reordered pool hands the argument registers to ordinary
        // temporaries first, which the call staging must then evict (an extra
        // callee-saved register or copy per call); there the parameters reach
        // their ABI registers through the allocator's `reg_hints` instead.
        if !has_calls
            && crate::backend::regalloc::x86_param_caller_homes_safe_with_config(
                func,
                &self.state.ra_config,
            )
        {
            let preferred = [14u8, 15, 16, 12, 13, 10, 11];
            caller_saved_regs.sort_by_key(|reg| {
                preferred
                    .iter()
                    .position(|&id| id == reg.0)
                    .unwrap_or(preferred.len())
            });
        }

        // Note: promoting caller-saved registers to callee-saved does NOT work
        // because the x86-64 SysV ABI defines the callee-saved set. When we
        // promote r11 to callee-saved in function A and A calls function B,
        // B (following the ABI) freely clobbers r11. A's "callee-saved" r11
        // value is destroyed. The fix requires per-call save/restore, not
        // promotion. See binary size investigation in project memory.

        let (needs_sext_set, implicit_sext_set, signed_i32_defs) =
            signed_i32_home_requirements(func);
        self.skip_i32_sext = needs_sext_set.is_empty();
        self.needs_sext_values = needs_sext_set;
        self.implicit_sext_values = implicit_sext_set;
        self.signed_i32_defs = signed_i32_defs;

        // PF-16b: non-negative 32-bit bitop/masked results have bit 31 provably
        // zero, so their widening casts and SIB index uses can take the
        // unsigned (movl) path (see collect_bitop_nonneg_values).
        self.bitop_nonneg_values = crate::backend::generation::collect_bitop_nonneg_values(func);
        self.zext_loaded_values.clear();
        self.narrow_call_arg_sign_casts = sign_casts_read_only_as_call_args(func);

        // ── Value type map, use counts and Cmp→consumer flag fusion ──────
        //
        // The codegen emits IR instructions strictly in order. When a Cmp's
        // result is consumed ONLY by the immediately-following Select or
        // CondBranch (same block, no instruction in between), the boolean
        // materialization (setcc/movzbl/store) is redundant: the flags set by
        // the cmp/test are still live. We record such Cmp destinations in
        // `fused_cmp_dests`; the Cmp emitter then skips setcc and the
        // consumer emits `jcc`/`cmovcc` directly. This is the single biggest
        // instruction-count win in branch-heavy code (gzip's longest_match).
        //
        // Soundness: the Cmp handler only skips setcc when the map proves the
        // consumer is next, and the dispatch loop emits that pair adjacently.
        // MachInst explicitly declines fused Cmp and Select candidates so it
        // cannot bypass this pending-flags handshake.
        {
            let mut use_counts: FxHashMap<u32, u32> = FxHashMap::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    for_each_operand_in_instruction(inst, |op| {
                        if let Operand::Value(v) = op {
                            *use_counts.entry(v.0).or_insert(0) += 1;
                        }
                    });
                }
                for_each_operand_in_terminator(&block.terminator, |op| {
                    if let Operand::Value(v) = op {
                        *use_counts.entry(v.0).or_insert(0) += 1;
                    }
                });
            }
            // Spill/reload WIDTH comes from the shared type map, so the stack
            // layout's slot sizing and the emitters' access width provably
            // agree: a value whose Copy/Phi-propagated type is 64-bit must not
            // be narrowed to a 4-byte slot that a `movq` reload would read
            // past (the -O2 preboot-ZSTD "compressed data is corrupt"
            // miscompile).  See `backend::common::compute_value_type_map`.
            let value_types = crate::backend::common::compute_value_type_map(func);

            self.rorx_masked_shifts.clear();
            if self.bmi2_enabled && super::isel::rorx_allowed() {
                let mut shift_defs: FxHashMap<u32, (u32, u32)> = FxHashMap::default();
                for block in &func.blocks {
                    for inst in &block.instructions {
                        if let Instruction::BinOp {
                            dest,
                            op: IrBinOp::LShr | IrBinOp::AShr,
                            rhs: Operand::Const(c),
                            ty,
                            ..
                        } = inst
                        {
                            if use_counts.get(&dest.0).copied() != Some(1) {
                                continue;
                            }
                            let width: u32 = match ty {
                                IrType::I32 | IrType::U32 => 32,
                                IrType::I64 | IrType::U64 => 64,
                                _ => continue,
                            };
                            let Some(raw) = c.to_i64() else { continue };
                            let amount = (raw as u32) & (width - 1);
                            if amount >= 1 && amount < width {
                                shift_defs.insert(dest.0, (width, amount));
                            }
                        }
                    }
                }
                if !shift_defs.is_empty() {
                    for block in &func.blocks {
                        for inst in &block.instructions {
                            match inst {
                                Instruction::BinOp {
                                    op: IrBinOp::And,
                                    lhs,
                                    rhs,
                                    ..
                                } => {
                                    let pair = match (lhs, rhs) {
                                        (Operand::Value(v), Operand::Const(c))
                                        | (Operand::Const(c), Operand::Value(v)) => Some((v.0, c)),
                                        _ => None,
                                    };
                                    if let Some((vid, c)) = pair
                                        && let Some(&(width, amount)) = shift_defs.get(&vid)
                                        && let Some(raw) = c.to_i64()
                                    {
                                        let mask = if width == 32 {
                                            (raw as u32) as u64
                                        } else {
                                            raw as u64
                                        };
                                        let clear_limit = 1u64 << (width - amount);
                                        if mask < clear_limit {
                                            self.rorx_masked_shifts.insert(vid);
                                        }
                                    }
                                }
                                Instruction::Cast {
                                    src: Operand::Value(v),
                                    to_ty,
                                    ..
                                } => {
                                    if let Some(&(width, amount)) = shift_defs.get(&v.0) {
                                        let kept_bits: u32 = match to_ty {
                                            IrType::I8 | IrType::U8 => 8,
                                            IrType::I16 | IrType::U16 => 16,
                                            IrType::I32 | IrType::U32 if width == 64 => 32,
                                            _ => 999,
                                        };
                                        if kept_bits <= width - amount {
                                            self.rorx_masked_shifts.insert(v.0);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            // Find fused Cmp → Select/CondBranch pairs: the consumer must be
            // the immediately-following instruction (or the block terminator)
            // and the Cmp dest must have exactly one use.
            //
            // CHAIN EXTENSION: a run of `Copy` instructions between the Cmp
            // and the consumer is also fuseable — a Copy emits a plain
            // flag-neutral `movq` (and is often coalesced away entirely), so
            // the flags set by the Cmp survive to the consumer. Only Copy is
            // allowed in the chain (anything else could clobber flags or be a
            // different consumer).
            // Maps a fused Cmp's dest value to the FINAL value of the copy
            // chain that feeds the consumer (== the cmp dest when the
            // consumer is adjacent). The Cmp emitter records pending flags
            // under the chain-end value so the consumer matches.
            let mut fused: FxHashMap<u32, u32> = FxHashMap::default();
            // Forwarding Copy/Cast destinations in fused chains: their value is
            // never materialized, so the emitters must skip them (see
            // fused_forward_dests on the emitter state).
            let mut fused_forward: crate::common::fx_hash::FxHashSet<u32> =
                crate::common::fx_hash::FxHashSet::default();
            let bit_test_flags = super::comparison::bit_test_flag_fusion_enabled();
            for block in &func.blocks {
                let insts = &block.instructions;
                for (ii, inst) in insts.iter().enumerate() {
                    if let Some((dest, ty, op)) = flag_producer(inst, bit_test_flags) {
                        if use_counts.get(&dest.0).copied().unwrap_or(0) != 1 {
                            continue;
                        }
                        // Wide ints (I128/U128) route to emit_i128_cmp and
                        // never participate in pending_cmp. Float compares
                        // now fuse for the RELATIONAL operators only
                        // (Sgt/Sge/Slt/Sle and unsigned peers): ucomisd sets
                        // CF/ZF/PF such that `ja`/`jae`/`jb`/`jbe` give the
                        // correct ordered result (NaN → unordered → false on
                        // all of them). Eq/Ne need the parity bit, so they
                        // stay materialized (setnp+sete / setp+setne) and are
                        // NOT fused here.
                        if crate::backend::generation::is_wide_int_type(*ty) {
                            continue;
                        }
                        let is_fp = matches!(
                            ty,
                            crate::common::types::IrType::F32 | crate::common::types::IrType::F64
                        );
                        if is_fp {
                            let relational = matches!(
                                op,
                                crate::ir::reexports::IrCmpOp::Sgt
                                    | crate::ir::reexports::IrCmpOp::Sge
                                    | crate::ir::reexports::IrCmpOp::Slt
                                    | crate::ir::reexports::IrCmpOp::Sle
                                    | crate::ir::reexports::IrCmpOp::Ugt
                                    | crate::ir::reexports::IrCmpOp::Uge
                                    | crate::ir::reexports::IrCmpOp::Ult
                                    | crate::ir::reexports::IrCmpOp::Ule
                            );
                            // Eq/Ne fuse too (CondBranch only, like every FP
                            // fusion): a SELF-compare needs PF alone (`r != r`
                            // is `jp`), any other pair branches on PF then ZF
                            // (`jp; jne` / `jp; je`) -- GCC/Clang's shape, no
                            // setp/setne/or/movzbl/test chain.
                            let eq_ne = matches!(
                                op,
                                crate::ir::reexports::IrCmpOp::Eq
                                    | crate::ir::reexports::IrCmpOp::Ne
                            );
                            if !relational && !eq_ne {
                                continue;
                            }
                        } else if !ty.is_integer() {
                            continue;
                        }
                        // Walk forward over Copies that forward the cmp value.
                        let mut cur = dest.0;
                        let mut k = ii + 1;
                        let mut is_consumer = false;
                        let mut chain_single_use = true;
                        let mut forward_dests: Vec<u32> = Vec::new();
                        while k < insts.len() {
                            match &insts[k] {
                                Instruction::Copy {
                                    dest: cd,
                                    src: Operand::Value(sv),
                                } if sv.0 == cur => {
                                    // Flag-neutral forwarding copy.
                                    //
                                    // SOUNDNESS: with flag fusion, the Cmp
                                    // SKIPS materializing the boolean, so `dest`
                                    // and every intermediate copy destination are
                                    // NEVER WRITTEN (the copies just forward a
                                    // stale register). It is therefore only safe
                                    // to fuse if EVERY value in the chain is used
                                    // EXACTLY ONCE (only by the forwarding copy /
                                    // the final select-or-branch). If any
                                    // intermediate value is read by any other
                                    // instruction (a store, a call argument, a
                                    // return, an ALU...), that read sees the
                                    // never-materialized stale bool — a
                                    // miscompile. (The old code only checked the
                                    // FINAL value's use count, missing reads of
                                    // intermediate copies → expat runtests
                                    // segfault in the accounting tests.)
                                    if use_counts.get(&cd.0).copied().unwrap_or(0) != 1 {
                                        chain_single_use = false;
                                        break;
                                    }
                                    forward_dests.push(cd.0);
                                    cur = cd.0;
                                    k += 1;
                                }
                                // A widening/shrinking integer Cast of the
                                // boolean is also flag-neutral: it emits a
                                // plain mov/movzx/movsx that leaves the Cmp's
                                // flags intact, and (like the Copy above) its
                                // destination is never read by anything other
                                // than the next chain link or the consumer.
                                // This is what lets the range-check fold's
                                // `Cmp -> Cast(bool, I8->I64) -> CondBranch`
                                // fuse into `cmp; jcc` (Expat's name scanner).
                                Instruction::Cast {
                                    dest: cd,
                                    src: Operand::Value(sv),
                                    from_ty,
                                    to_ty,
                                } if sv.0 == cur && from_ty.is_integer() && to_ty.is_integer() => {
                                    if use_counts.get(&cd.0).copied().unwrap_or(0) != 1 {
                                        chain_single_use = false;
                                        break;
                                    }
                                    forward_dests.push(cd.0);
                                    cur = cd.0;
                                    k += 1;
                                }
                                // IS-07: a flag-neutral, side-effect-free,
                                // boolean-independent data movement between
                                // the Cmp and its Select consumer does not
                                // disturb the fusion — the flags survive
                                // mov/movz/movs/lea untouched, and the Cmp's
                                // boolean is still consumed by the SAME
                                // select (use_counts==1 on the Cmp dest is
                                // checked before the walk starts). This is
                                // the `limit` clamp shape:
                                //   cmp x>100; movslq x, x64; select(100, x64)
                                // which previously lost the fusion to the
                                // intervening widening move and fell back to
                                // setcc+movzbl+testq+cmovne (4 extra
                                // instructions). These instructions are NOT
                                // boolean forwarding (their values must and
                                // do emit normally) — they are transparent
                                // to the handshake, so they are neither
                                // chained nor added to fused_forward.
                                // Accepted kind: a widening integer cast of
                                // an UNRELATED value — its emission (any
                                // path: mature direct move, accumulator
                                // staging, or a MachInst-queued movslq) is
                                // pure data movement and leaves EFLAGS
                                // untouched. Deliberately NOT accepted:
                                // UnaryOp (Neg/Not write flags), BinOp
                                // (writes flags), GEP (scaled indices may
                                // emit imul — writes flags), anything that
                                // touches memory or the pending boolean.
                                Instruction::Cast {
                                    src: Operand::Value(sv),
                                    from_ty: ft,
                                    to_ty: tt,
                                    ..
                                } if sv.0 != cur
                                    && ft.is_integer()
                                    && tt.is_integer()
                                    && tt.size() > ft.size() =>
                                {
                                    k += 1;
                                }
                                Instruction::Select {
                                    cond: Operand::Value(v),
                                    ..
                                } if v.0 == cur => {
                                    // The copy chain must terminate here (the
                                    // final value has exactly one use: this
                                    // select). FP relational Cmps may NOT
                                    // fuse into a Select: the Select consumer
                                    // reads `pending_cmp` (integer jcc), not
                                    // `pending_fp_cmp`, so fusing would skip
                                    // the boolean materialization while the
                                    // Select still expects to read it — a
                                    // miscompile. FP fusion is CondBranch-only.
                                    if !is_fp && use_counts.get(&cur).copied().unwrap_or(0) == 1 {
                                        is_consumer = true;
                                    }
                                    break;
                                }
                                _ => break,
                            }
                        }
                        if is_consumer && chain_single_use {
                            fused.insert(dest.0, cur);
                            fused_forward.extend(forward_dests.iter().copied());
                        } else if !is_consumer
                            && chain_single_use
                            && k == insts.len()
                            && insts.len() >= 1
                        {
                            // Check the block terminator as the consumer.
                            if let Terminator::CondBranch {
                                cond: Operand::Value(v),
                                ..
                            } = &block.terminator
                            {
                                if v.0 == cur && use_counts.get(&cur).copied().unwrap_or(0) == 1 {
                                    fused.insert(dest.0, cur);
                                    fused_forward.extend(forward_dests.iter().copied());
                                }
                            }
                        }
                    }
                }
            }
            // ── Compare-replay set ───────────────────────────────────────────
            // Cmps whose single use is a Select (or the block-terminator
            // CondBranch) but NOT adjacent to the Cmp cannot use the pending-
            // flag handshake (an intervening ALU instruction — e.g. the
            // `m - WSIZE` sub in fill_window's prev[] loop — clobbers the
            // flags). For those, the Cmp skips setcc/movzbl entirely and the
            // consumer re-emits `cmp` from the recorded operands, then uses
            // cmovcc/jcc directly. This removes the
            // setcc/movzbl + testq (3 instructions) per select in hot loops.
            //
            // Candidate selection lives in
            // comparison::compute_cmp_replay_scan — the SAME function the
            // RA-link builder consumes below, so allocator and emitter can
            // never disagree about which operands are read at the consumer
            // position.
            //
            // Home soundness is decided POST-RA (prune_replay_entries): a
            // register-homed operand is safe because its interval was
            // extended to the consumer position through RegAllocConfig::
            // folded_index_uses; a slot-homed operand is always safe; an
            // operand with no home at all (never-materialized) prunes the
            // entry (the Cmp then materializes its boolean normally).
            let replay_scan = super::comparison::compute_cmp_replay_scan(func, &use_counts, &fused);
            self.cmp_replay_operand_links = replay_scan.operand_links;
            self.cmp_replay = replay_scan.replay;
            self.cmp_replay_multi = replay_scan.replay_multi;
            self.cmp_replay_gaps = replay_scan.replay_gaps;
            // FP-SELECT (S05): float Cmps whose boolean feeds only Selects.
            // The Cmp emitter skips the ucomisd/setcc boolean entirely; every
            // select re-derives a vcmpsd/vcmpss mask from the recorded
            // operands and blends the FP arms with vblendvpd/vblendvps (gcc
            // emits exactly this). Pruned post-RA like cmp_replay: a select
            // whose operands became unreadable falls back to re-materializing
            // the boolean (emit_fp_cmp_boolean) and the ordinary cmov path.
            self.fp_select_cmps = replay_scan.fp_select;
            // DE MORGAN SPLIT (branch-join): And/Or dests whose branch
            // re-emits both comparisons. Stored UNPRUNED here; the
            // post-slot-assignment prune below (after
            // calculate_stack_space_common) drops entries whose operands
            // are unreadable at the terminator and builds the skip set.
            self.demorgan_branch = replay_scan.demorgan;
            self.demorgan_skip.clear();

            // Compare-exchange success flags whose only reader is the
            // conditional branch right behind them (see
            // `fused_cmpxchg_dests`). The 16-byte form is a libatomic call
            // or a CMPXCHG16B sequence of its own and keeps its boolean.
            // Every use counts for the two atomic sets below, a pointer
            // operand included (`*p++` on an atomic `p` loads through the
            // previous value): `use_counts` sees `Operand`s only, which is
            // all a compare's boolean can be and not all these can.
            let mut atomic_uses: FxHashMap<u32, u32> = FxHashMap::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::AtomicRmw { dest, .. }
                    | Instruction::AtomicCmpxchg { dest, .. } = inst
                    {
                        atomic_uses.entry(dest.0).or_insert(0);
                    }
                }
            }
            if !atomic_uses.is_empty() {
                for block in &func.blocks {
                    for inst in &block.instructions {
                        inst.for_each_used_value(|v| {
                            if let Some(n) = atomic_uses.get_mut(&v) {
                                *n += 1;
                            }
                        });
                    }
                    block.terminator.for_each_used_value(|v| {
                        if let Some(n) = atomic_uses.get_mut(&v) {
                            *n += 1;
                        }
                    });
                }
            }
            // Read-modify-writes whose previous value nobody reads (see
            // `unused_atomic_rmw_dests`).
            self.unused_atomic_rmw_dests.clear();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::AtomicRmw { dest, .. } = inst {
                        if atomic_uses.get(&dest.0) == Some(&0) {
                            self.unused_atomic_rmw_dests.insert(dest.0);
                        }
                    }
                }
            }
            self.fused_cmpxchg_dests.clear();
            if super::comparison::cmpxchg_flag_fusion_enabled() {
                for block in &func.blocks {
                    let (
                        Some(Instruction::AtomicCmpxchg {
                            dest,
                            ty,
                            returns_bool: true,
                            ..
                        }),
                        Terminator::CondBranch {
                            cond: Operand::Value(cond),
                            ..
                        },
                    ) = (block.instructions.last(), &block.terminator)
                    else {
                        continue;
                    };
                    if cond.0 == dest.0
                        && atomic_uses.get(&dest.0) == Some(&1)
                        && !crate::backend::generation::is_wide_int_type(*ty)
                    {
                        self.fused_cmpxchg_dests.insert(dest.0);
                    }
                }
            }

            self.fused_cmp_dests = fused;
            self.fused_forward_dests = fused_forward;
            self.value_use_counts = use_counts;
            let (negs, ands) =
                super::alu::collect_blsi_fusions(func, &self.value_use_counts, self.bmi1_enabled);
            self.blsi_fused_neg_dests = negs;
            self.blsi_fused_and_sources = ands;

            self.value_types = value_types;

            // Values whose 16-byte i128 slot home is written EAGERLY at
            // their definition: the ParamRef of an i128 parameter (the
            // prologue's param pre-store spills the incoming pair) and the
            // result of a call returning a 16-bit... a 128-bit aggregate
            // (the call-result machinery writes the pair to the slot).
            // These are the only slot-homed i128 values the typed store
            // route may READ: a value computed into the accumulator pair
            // by arithmetic or an inlined vector builtin has no slot
            // writer of its own — its slot is stale until a mature-path
            // store materializes it (builtin_ia32_vector_value regression:
            // the inlined maxps/minps result read zeros through the
            // un-written slot).
            let mut coherent_i128_homes = crate::common::fx_hash::FxHashSet::default();
            // (dest, source-value) edges for the Copy/Load propagation pass.
            let mut home_writes: Vec<(u32, Option<u32>)> = Vec::new();
            // Does the function move 16-byte values through XMM registers?
            // See `function_has_xmm128_traffic`; decided in this same walk.
            let mut xmm128_traffic = false;
            // THIS function's parameter classes, classified on the first
            // 128-bit ParamRef (most functions have none).  The emitter's
            // `state.param_classes` cannot answer here: it is installed by
            // `emit_store_params_impl`, which runs after this scan, so at
            // this point it still holds the PREVIOUSLY emitted function's
            // classes.  Reading it marked a stack-passed 128-bit parameter
            // coherent whenever the previous function happened to take a
            // register pair at the same index (and refused a genuine
            // register pair in the opposite case).
            let mut own_param_classes: Option<Vec<ParamClass>> = None;
            for block in &func.blocks {
                for inst in &block.instructions {
                    xmm128_traffic = xmm128_traffic || instruction_has_xmm128_traffic(inst);
                    match inst {
                        Instruction::ParamRef {
                            dest,
                            param_idx,
                            ty,
                        } if matches!(ty, IrType::I128 | IrType::U128) => {
                            let classes = own_param_classes
                                .get_or_insert_with(|| self.classify_params_of(func));
                            let is_i128_param = classes
                                .get(*param_idx)
                                .is_some_and(|c| matches!(c, ParamClass::I128RegPair { .. }));
                            if is_i128_param {
                                coherent_i128_homes.insert(dest.0);
                            }
                        }
                        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
                            if let Some(dest) = info.dest {
                                if matches!(info.return_type, IrType::I128 | IrType::U128) {
                                    coherent_i128_homes.insert(dest.0);
                                }
                            }
                        }
                        // A Copy from a coherent source eagerly writes the
                        // dest's home (the mature i128 copy materializes
                        // the pair into the dest slot); a load's dest home
                        // is written by the load itself. Propagate to a
                        // fixpoint so Copy chains stay coherent.
                        Instruction::Copy { dest, src } => {
                            if let Operand::Value(v) = src {
                                home_writes.push((dest.0, Some(v.0)));
                            }
                        }
                        Instruction::Load {
                            dest,
                            ty,
                            seg_override: _,
                            ..
                        } if matches!(ty, IrType::I128 | IrType::U128) => {
                            home_writes.push((dest.0, None));
                        }
                        _ => {}
                    }
                }
            }
            loop {
                let mut grew = false;
                for (dest, src) in &home_writes {
                    let coherent = match src {
                        Some(v) => coherent_i128_homes.contains(v),
                        None => true,
                    };
                    if coherent && coherent_i128_homes.insert(*dest) {
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
            self.coherent_i128_homes = coherent_i128_homes;
            // A `_Float128` the function itself returns or receives is XMM
            // traffic with no instruction to show for it.
            let own_f128 = func.ret_is_f128_sse
                || own_param_classes
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|c| {
                        matches!(
                            c,
                            ParamClass::F128SseReg { .. } | ParamClass::F128Stack { .. }
                        )
                    });
            self.i128_pair_relay =
                super::isel::i128_pair_relay_allowed() && !xmm128_traffic && !own_f128;
            self.i128_block_copies = if self.i128_pair_relay {
                collect_i128_block_copies(func)
            } else {
                FxHashSet::default()
            };
        }

        // Direct scalar global accesses and safely reconstructible global
        // address roots never need a register or stack home. The former become
        // `sym(%rip)` Load/Store operands; the latter are recreated only at
        // audited Add/Sub/GEP uses as `leaq sym(%rip)` plus the live offset.
        // Filtering GOT/TLS identities before either analysis is the critical
        // fail-closed contract: full PIC and weak PIE externs still materialize.
        let never_materialized = {
            let mut gmap = crate::backend::generation::build_global_addr_map_for(
                func,
                &self.state.tls_symbols,
            );
            gmap.retain(|_, sym| {
                // Strip a composed constant displacement. Symbol names emitted
                // by C cannot contain '+'; '-' here is only the map's suffix.
                let base = sym.split(['+', '-']).next().unwrap_or(sym);
                !self.state.needs_got_for_addr(base)
                    && !self.state.tls_symbols.contains(base)
                    && !self.state.absolute_symbols.contains(base)
            });
            let mut set =
                crate::backend::generation::build_foldable_global_addr_set_for(func, &gmap);
            set.extend(
                crate::backend::generation::build_rematerializable_global_addr_set_for(func, &gmap),
            );

            // PF-07: rematerializing an indexed symbol base re-emits
            // `leaq sym(%rip), %rcx` at EVERY access. Non-PIC code pays
            // nothing (the absolute `sym(,%idx,4)` SIB form needs no base
            // register), but PIC code pays one lea per iteration of any loop
            // containing the access. When the GlobalAddr is defined at a
            // STRICTLY SHALLOWER loop depth than an indexed consumer
            // (the hoisted-address, table-driven-loop shape: CRC-32 tables,
            // expat's name lookup, hash tables), keep it RA-eligible so it
            // gets a register home and the SIB load reads the home directly
            // — exactly what GCC hoists for this shape.
            let mut promoted: FxHashSet<u32> = FxHashSet::default();
            if self.state.pic_mode && !set.is_empty() {
                let depths = global_addr_loop_depths(func, &set);
                let mut promote: crate::common::fx_hash::FxHashSet<u32> =
                    crate::common::fx_hash::FxHashSet::default();
                for (block_idx, block) in func.blocks.iter().enumerate() {
                    let consumer_depth =
                        depths.get(block_idx).copied().unwrap_or_else(|| usize::MAX);
                    for inst in &block.instructions {
                        let Instruction::GetElementPtr {
                            base,
                            offset: Operand::Value(_),
                            ..
                        } = inst
                        else {
                            continue;
                        };
                        if !set.contains(&base.0) {
                            continue;
                        }
                        // The base's def block depth: find where the
                        // GlobalAddr (or its chain root) is defined.
                        let def_depth = gaddr_def_block(func, base.0, &gmap)
                            .and_then(|b| depths.get(b).copied())
                            .unwrap_or(consumer_depth);
                        if consumer_depth > def_depth {
                            promote.insert(base.0);
                        }
                    }
                }
                for v in &promote {
                    set.remove(v);
                }
                promoted = promote;
            }

            self.state.promoted_global_addr_homes = promoted;
            // Omitted TLS roots: the direct TLS hooks fold every access, the
            // emitter never writes them; a home would only cost a register.
            set.extend(self.state.omitted_tls_roots.keys().copied());
            self.state.never_materialized_values = set.clone();
            set
        };

        // Lever-1 port from i686 (session 23, extended session 24):
        // immediately-consumed values flow through the accumulator WITHOUT a
        // home. x86-64's store_rax_to has the immediately_consumed skip
        // branch and operand_to_rax / operand_to_callee_reg consult the acc
        // cache, so denying the home removes the `movq %rax,%reg`
        // materialisation + the consumer's home read, freeing a register.
        //
        // SOUNDNESS (why this is scoped per consumer class): unlike i686,
        // x86-64 codegen is NOT uniformly accumulator-centric — BinOps take a
        // register-direct path, and the acc cache holds only ONE value, so a
        // consumer that reads a home register instead of the accumulator
        // would read garbage for a home-less value (session 23: the full set
        // corrupted live pointers, simd_sse2_arith SIGSEGV).  Each consumer
        // class is therefore enabled only after its emission path is proven
        // to read through the accumulator.  Classes are selected via
        // CCC_X64_NOHOME_CLASSES (comma-separated subset of
        // ret,store,copy,cast,unary,binop,cmp); default "ret" (the proven
        // class).  "all" enables every class (for auditing only).
        //
        // DEFAULT (session-24 per-class audit on the 352-test battery):
        //   ret, store, copy, cast, unary, binop  — each 352+6 clean.
        //   cmp  — EXCLUDED: the COMPARE-REPLAY mechanism re-emits a skipped
        //          Cmp at its (possibly later) consumer; a home-less LHS only
        //          lives in %rax at the original point, so a replayed compare
        //          reads a clobbered accumulator (simd_sse2_arith SIGSEGV).
        let never_materialized = if self.state.ra_config.no_x64_immed_nohome {
            never_materialized
        } else {
            let classes = self.state.ra_config.x64_nohome_classes.as_str();
            let has = |c: &str| classes == "all" || classes.split(',').any(|x| x.trim() == c);
            let skip: crate::common::fx_hash::FxHashSet<u32> =
                crate::backend::regalloc::analyze_accumulator_assignments_with_config(
                    func,
                    crate::backend::regalloc::AccumulatorPolicy {
                        operand_order: crate::backend::regalloc::AccumulatorOperandOrder::LhsFirst,
                        return_consumes_accumulator: false,
                    },
                    &self.state.ra_config,
                )
                .into_iter()
                .map(|a| a.value_id)
                .collect();
            if skip.is_empty() {
                never_materialized
            } else {
                use crate::ir::reexports::{Instruction, Operand, Terminator};
                // Classify every value by its (single) consumer instruction.
                let mut cls_of: crate::common::fx_hash::FxHashMap<u32, &'static str> =
                    crate::common::fx_hash::FxHashMap::default();
                for block in &func.blocks {
                    for inst in &block.instructions {
                        let mut mark = |op: &Operand, cls: &'static str| {
                            if let Operand::Value(v) = op {
                                cls_of.insert(v.0, cls);
                            }
                        };
                        match inst {
                            Instruction::Store { val, .. } => mark(val, "store"),
                            Instruction::Cast { src, .. } => mark(src, "cast"),
                            Instruction::UnaryOp { src, .. } => mark(src, "unary"),
                            Instruction::Copy { src, .. } => mark(src, "copy"),
                            // RMW split (2026-09-08): a value consumed as the
                            // LHS of a two-address read-modify-write integer
                            // BinOp (the ops with follow hints: Add/Sub/And/
                            // Or/Xor/Mul/Shl/AShr/LShr/RotateLeft/RotateRight)
                            // is classified "rmw", NOT "binop". The follow
                            // machinery can home such a value for FREE on the
                            // dying producer's register and the consumer then
                            // re-enters the same register in place — the ARX
                            // gold shape (chacha20: addl/xorl/roll chains with
                            // zero movs, 153- vs 220-insn loop). The
                            // accumulator carrier can only tie that (consumer
                            // reg-direct: movq %rax,%dst copy) or lose it
                            // (chained acc). The accumulator stays the right
                            // carrier only for consumers that cannot consume
                            // in place: div/rem/BitTest (rax-resident, no
                            // follow hint) keep the legacy "binop" class.
                            // Selectable for bisection via
                            // CCC_X64_NOHOME_CLASSES=...,rmw.
                            Instruction::BinOp { lhs, op, ty, .. } => {
                                let rmw = ty.is_integer()
                                    && !matches!(ty, IrType::I128 | IrType::U128)
                                    && matches!(
                                        op,
                                        IrBinOp::Add
                                            | IrBinOp::Sub
                                            | IrBinOp::And
                                            | IrBinOp::Or
                                            | IrBinOp::Xor
                                            | IrBinOp::Mul
                                            | IrBinOp::Shl
                                            | IrBinOp::AShr
                                            | IrBinOp::LShr
                                            | IrBinOp::RotateLeft
                                            | IrBinOp::RotateRight
                                    );
                                mark(lhs, if rmw { "rmw" } else { "binop" });
                            }
                            Instruction::Cmp { lhs, .. } => mark(lhs, "cmp"),
                            _ => {}
                        }
                    }
                    if let Terminator::Return(Some(Operand::Value(v))) = &block.terminator {
                        cls_of.insert(v.0, "ret");
                    }
                }
                // A narrowing cast is a semantic operation even when its only
                // consumer immediately widens the result again. Its destination
                // must retain a home: otherwise the cast->cast no-home handoff
                // can expose the pre-truncation register value to the widening
                // cast. zlib-ng's bi_reverse hit exactly U32->U8->U64 and used
                // 8188 instead of (uint8_t)8188, corrupting Huffman codes.
                let mut narrowing_cast_values = crate::common::fx_hash::FxHashSet::default();
                for block in &func.blocks {
                    for inst in &block.instructions {
                        if let Instruction::Cast {
                            dest,
                            src,
                            from_ty,
                            to_ty,
                            ..
                        } = inst
                        {
                            if from_ty.is_integer()
                                && to_ty.is_integer()
                                && to_ty.size() < from_ty.size()
                            {
                                // Protect both sides. Keeping only the result
                                // homed fixes optimized register-direct chains;
                                // keeping the input homed also prevents the O0
                                // load/cast handoff from redirecting a full-width
                                // load into the narrow result without emitting
                                // the truncation.
                                narrowing_cast_values.insert(dest.0);
                                if let Operand::Value(src) = src {
                                    narrowing_cast_values.insert(src.0);
                                }
                            }
                        }
                    }
                }
                // A Cmp dest consumed by an integer Cast/Copy is classified
                // as "cast"/"copy" and would otherwise lose its home. The
                // Cmp emitter then skips setcc (nothing to write) and the
                // Cast reads the compare's *operand* register — typically
                // the size/level being tested — instead of 0/1.
                // zlib-ng `zng_deflateSetParams`: `int32_t buf_error =
                // param->size < min_size` became `buf_error = size`, so a
                // 4-byte buffer was reported as Z_BUF_ERROR.
                // Flag fusion (`fused_cmp_dests`) is the only legal way to
                // skip materializing a Cmp; nohome must not take that
                // decision for a compare result.
                let mut cmp_dests = crate::common::fx_hash::FxHashSet::default();
                for block in &func.blocks {
                    for inst in &block.instructions {
                        if let Instruction::Cmp { dest, .. } = inst {
                            cmp_dests.insert(dest.0);
                        }
                    }
                }
                let mut set = never_materialized;
                set.extend(skip.into_iter().filter(|v| {
                    !cmp_dests.contains(v)
                        && !narrowing_cast_values.contains(v)
                        && cls_of.get(v).is_some_and(|c| has(c))
                }));
                set
            }
        };
        // Fusion-certified Cmp chains (flag consumers) are never materialized:
        // the Cmp skips setcc and the Select/CondBranch reads live flags.
        // Their register homes would be PHANTOM — assigned, never written —
        // and a phantom co-holder is indistinguishable from a real one to the
        // allocator's interference checks: in split-latch loops it blocks the
        // apply-phase phi-coalescing override (adler_split's s-chain kept a
        // `movq %r10, %r8` per iteration because the fused exit Cmp's home
        // sat in %r8) and the scan's birth-at-death register handoff. The
        // same rule applies to a BLSI-fused Neg: its only And consumer reads
        // the original source instead, so the Neg result must have neither a
        // register home nor a spill slot. The fusion collector proves that
        // it has exactly that one consumer before admitting it here.
        // Certified never-written values may hold no home at all. Replay
        // Cmps and materialized booleans keep their homes (they are not in
        // `fused_cmp_dests`/`fused_forward_dests` by construction).
        // Folded frame addresses are the same phantom class: the emitter
        // skips the producer and folds `disp(%rsp)` into every access, so a
        // home is never written (see collect_never_materialized_frame_addrs
        // for why the skip cannot be refused). Entry-block frame addresses
        // used inside a loop with calls otherwise took callee-saved registers
        // from real loop state and left a dead push/pop pair behind.
        let never_materialized = {
            let mut set = never_materialized;
            set.extend(
                self.fused_cmp_dests
                    .keys()
                    .chain(self.fused_cmp_dests.values())
                    .copied()
                    .chain(self.fused_forward_dests.iter().copied()),
            );
            // The And emitter reads the original x directly, so the one-use
            // Neg result has no machine-code consumer. Excluding it from both
            // the stack-layout and register-allocation views prevents a stale
            // stack slot or phantom RA home from taxing an otherwise one-op
            // BLSI lowering.
            self.state
                .never_materialized_values
                .extend(self.blsi_fused_neg_dests.iter().copied());
            set.extend(self.blsi_fused_neg_dests.iter().copied());
            let frame_addrs =
                crate::backend::generation::collect_never_materialized_frame_addrs(func);
            self.state
                .never_materialized_values
                .extend(frame_addrs.iter().copied());
            set.extend(frame_addrs);
            // Frame-rooted indexed folds depend on the index home, so they
            // stay out of the slot-free set: RA-side exclusion only, and a
            // spilled index materialises the address into the kept slot.
            set.extend(crate::backend::generation::collect_frame_indexed_fold_dests(self, func));
            set
        };

        // SysV AMD64 argument registers present in the caller-saved pool
        // (r8, r9, rdi, rsi and — when enabled — rdx). A value consumed as a
        // call argument must not be homed in one of these: the staging writes
        // them in order before reading the value (`printf("%d %d", add(3,4),
        // mul(3,4))` read the mul result out of the format-string register).
        if self.state.disable_regalloc {
            available_regs.clear();
            caller_saved_regs.clear();
        }
        let call_arg_regs = vec![
            crate::backend::regalloc::PhysReg(12), // r8
            crate::backend::regalloc::PhysReg(13), // r9
            crate::backend::regalloc::PhysReg(14), // rdi
            crate::backend::regalloc::PhysReg(15), // rsi
            crate::backend::regalloc::PhysReg(16), // rdx
        ];
        // The indirect-call staging keeps the callee address in %r10 from
        // emit_call_spill_fptr until the `call *%r10`. NOTE the historical
        // x86-64 regalloc numbering swap in phys_reg_name(): PhysReg(10) is
        // named "r11" and PhysReg(11) is named "r10". The indirect target is
        // the literal "%r10", i.e. PhysReg(11).
        let indirect_target_regs = vec![crate::backend::regalloc::PhysReg(11)];
        // A branch fused directly with an asm-goto flag output has no use for
        // the boolean Load's machine value. Deny those one-use results a
        // phantom home; when the output object's complete access set consists
        // only of these branches, its alloca and trampoline stores are also
        // omitted by the same proof.
        let asm_cc_branch_values: FxHashSet<u32> =
            self.state.asm_cc_branch_values.keys().copied().collect();
        let asm_cc_branch_output_ptrs = self.state.asm_cc_branch_output_ptrs.clone();
        let mut never_materialized = never_materialized;
        never_materialized.extend(asm_cc_branch_values.iter().copied());
        never_materialized.extend(asm_cc_branch_output_ptrs.iter().copied());
        self.state
            .never_materialized_values
            .extend(asm_cc_branch_values);
        self.state
            .never_materialized_values
            .extend(asm_cc_branch_output_ptrs);
        // Out-parameter of the allocator: the IPA-RA kept registers it homed
        // values in (see `RegAllocConfig::ipa_regs`).
        let mut ipa_used: Vec<PhysReg> = Vec::new();
        let seg_indexed_fold = crate::backend::traits::ArchCodegen::supports_seg_indexed_fold(self);
        let fold_base_regs: Vec<crate::backend::regalloc::PhysReg> = available_regs
            .iter()
            .chain(caller_saved_regs.iter())
            .copied()
            .filter(|&r| super::emit::x86_const_fold_base_reg(r))
            .collect();
        let gap_fma_point_reads = crate::backend::generation::collect_gap_fma_point_reads(
            func,
            crate::backend::traits::ArchCodegen::supports_fused_float_mul_add(self),
            crate::backend::traits::ArchCodegen::fp_contract(self),
            crate::backend::traits::ArchCodegen::supports_fused_float_mul_sub(self)
                && std::env::var_os("CCC_NO_FMSUB").is_none(),
        );
        let (
            reg_assigned,
            cached_liveness,
            caller_save_spans,
            accumulator_assignments,
            ra_eligible,
        ) = crate::backend::stack_layout::run_regalloc_and_merge_clobbers_ipa_with_point_reads(
            func,
            available_regs,
            caller_saved_regs,
            &asm_clobbered_regs,
            &mut self.reg_assignments,
            &mut self.used_callee_saved,
            false,
            Some(never_materialized),
            call_arg_regs,
            indirect_target_regs,
            // Session 28: x86-64 emits SIB indexed addressing directly at
            // the Load/Store (emit_load_indexed/emit_store_indexed) AND
            // folds constant-offset GEPs with register bases
            // (const_offset_fold_reg_base_ok): BOTH forms consume address
            // registers RA-invisibly at the access position.
            // collect_folded_gep_links_all extends const-fold base intervals
            // plus indexed-fold base AND index intervals to their consumers,
            // so every address register survives intervening calls and value
            // staging (zlib-ng gz_reset NULL-store crash class).
            {
                // CMP-REPLAY operand reads (IS-09): the consumer re-emits
                // the comparison at the SELECT/CondBranch position, so a
                // REGISTER-homed operand's interval must extend to the
                // consumer — otherwise the allocator frees the register
                // at the original Cmp position and a later-defined value
                // reuses it (sqlite3 yy_shift compared state+415 instead
                // of state). The links map each operand to its Cmp dest,
                // whose single use marks the replay position; the
                // extension then treats the replayed read exactly like
                // the folded-GEP address reads this map already covers.
                // Links are a SUPERSET of what the emitter finally
                // accepts (built with an empty fused set is not needed:
                // the scan skipped fused dests, and those operands keep
                // their normal adjacency-synchronized ranges) — a
                // retained link for a pruned entry only over-constrains
                // the allocator, never under-constrains.
                let mut links = crate::backend::generation::collect_folded_gep_links_all(
                    func,
                    seg_indexed_fold,
                );
                for (operand, dests) in &self.cmp_replay_operand_links {
                    links
                        .entry(*operand)
                        .or_default()
                        .extend(dests.iter().copied());
                }
                links
            },
            gap_fma_point_reads,
            // const_offset_fold_reg_base_ok folds `C(%base)` for every GPR
            // home outside the emitter scratch set: defer the producers.
            fold_base_regs,
            &self.state.ra_config,
            &mut self.phi_chain,
            ipa_keep_regs,
            &mut ipa_used,
        );

        // IPA-RA: publish exactly the kept registers the fill homed values
        // in. A register no IPA home uses is an ordinary caller-saved
        // register here (any Phase-2 tenant never spans a call), so marking
        // it would only make the peephole treat it as read at every call and
        // add a verification obligation for nothing.
        self.ipa_keep = super::ipa_ra::KEEP_PHYS
            .iter()
            .filter(|(_, id)| ipa_used.iter().any(|r| r.0 == *id))
            .fold(0, |m, (fam, _)| m | fam);
        if self.ipa_keep == 0 {
            self.ipa_keep_callees.clear();
        }
        self.ipa_keep_spans.clear();
        if self.ipa_keep != 0 {
            if let Some(liv) = &cached_liveness {
                for iv in &liv.intervals {
                    let Some(reg) = self.reg_assignments.get(&iv.value_id) else {
                        continue;
                    };
                    if let Some(&(fam, _)) = super::ipa_ra::KEEP_PHYS
                        .iter()
                        .find(|&&(fam, id)| id == reg.0 && self.ipa_keep & fam != 0)
                    {
                        self.ipa_keep_spans.push((fam, iv.start, iv.end));
                    }
                }
            }
        }

        // Home-freshness bookkeeping (SOUNDNESS): reg_assignments is now THIS
        // function's final map. Build its inverse so note_dest_defined can
        // evict every other value sharing a destination's home register, and
        // start with nothing fresh — each value becomes fresh only at its
        // own defining instruction (ArchCodegen::note_dest_defined).
        self.home_fresh.clear();
        self.home_clobbered.clear();
        self.home_clobber_cause.clear();
        self.home_sharers.clear();
        self.value_live_segments.clear();
        self.home_transient_evictions.clear();
        self.home_block_end_points.clear();
        self.home_class_members = self
            .phi_chain
            .iter()
            .flat_map(|(&member, &rep)| [member, rep])
            .collect();
        self.home_write_state.clear();
        self.home_branch_snapshots.clear();
        self.home_branch_edge_srcs.clear();
        self.home_fallthrough = false;
        self.home_entry_pending = true;
        self.home_indirect_seen = false;
        for (&v, &reg) in &self.reg_assignments {
            self.home_sharers.entry(reg.0).or_default().push(v);
        }
        if let Some(liv) = &cached_liveness {
            let mut by_value: FxHashMap<u32, Vec<(u32, u32)>> = FxHashMap::default();
            for seg in &liv.segments {
                by_value
                    .entry(seg.value_id)
                    .or_default()
                    .push((seg.start, seg.end));
            }
            self.value_live_segments = by_value
                .into_iter()
                .map(|(v, ranges)| (v, super::emit::LiveSpans::from_ranges(ranges)))
                .collect();
            self.home_block_end_points = liv.block_ends.clone();
            self.home_block_end_points.sort_unstable();
        }
        self.index_home_liveness();
        self.call_fresh_snapshot.clear();

        // ── PF-07 post-RA demotion (dead-materialisation cleanup) ─────────
        // A promoted indexed-symbol base that the RA could not actually home
        // is pure dead weight as materialised: its indexed consumers refuse
        // the register-base fold (`can_indexed_addr_fold` consults register
        // homes only) and take the per-access `leaq sym(%rip)` symbol arm
        // regardless, while the GlobalAddr emission (kept alive only by the
        // promotion) writes the base once into %rax and stores it to a spill
        // slot that no consumer ever reads — two dead instructions and 8
        // dead frame bytes per such base (lz4 main: the hash_table/src_data
        // pair at block 0, slot 64). Demote it back to the
        // never-materialized set: every consumer of a pre-promotion set
        // member is foldable/rematable by construction (the set IS the
        // foldable ∪ rematerializable union), so this restores exactly the
        // pre-promotion code shape for that value and deletes the dead pair.
        // Bases that DID win a register home keep the hoisted shape — that
        // is the entire point of PF-07.
        {
            let unhomed: Vec<u32> = self
                .state
                .promoted_global_addr_homes
                .iter()
                .copied()
                .filter(|v| !self.reg_assignments.contains_key(v))
                .collect();
            for v in unhomed {
                self.state.promoted_global_addr_homes.remove(&v);
                self.state.never_materialized_values.insert(v);
            }
        }

        // ── MachInst window-allocator busy map ──────────────────────────────
        // Per-GPR live spans of every main-RA home, for the window allocator:
        // a register holding a value live ACROSS a MachInst window but never
        // referenced INSIDE it is invisible to operand-level interference, and
        // using it as a window scratch would silently clobber the value.
        // Derived from the RA assignments × the same liveness the allocator
        // itself used (hole-aware segments when present, fat intervals
        // otherwise — segments only ever shrink busy spans, never grow them).
        // XMM homes (ids ≥ 20) are irrelevant to the GPR scratch pool; rax
        // (accumulator) and rcx (shift scratch) are never MachInst window
        // homes, so they are simply not recorded.
        {
            self.machine_reg_busy.clear();
            if let Some(liv) = &cached_liveness {
                let segs = if liv.segments.is_empty() {
                    &liv.intervals
                } else {
                    &liv.segments
                };
                // Segments grouped by value once (in segment order), not
                // rescanned per assigned value: O(values x segments) was a
                // measurable share of whole compiles on large functions.
                let mut by_value: FxHashMap<u32, Vec<(u32, u32)>> = FxHashMap::default();
                for seg in segs {
                    by_value
                        .entry(seg.value_id)
                        .or_default()
                        .push((seg.start, seg.end));
                }
                for (&v, &reg) in &self.reg_assignments {
                    if reg.0 >= 20 {
                        continue; // XMM bank: not in the GPR window pool
                    }
                    let spans = self.machine_reg_busy.entry(reg.0).or_default();
                    if let Some(own) = by_value.get(&v) {
                        spans.extend_from_slice(own);
                    }
                }
            }
        }

        // ── CMP-REPLAY post-RA home pruning (IS-09) ─────────────────────────
        // The scan accepted every Value operand optimistically; now that
        // homes are final, keep only entries whose operands are readable at
        // the replay point:
        //   * pre-existing stack slot (param/alloca)  — always safe: the
        //     slot is written at the definition and never reused while the
        //     SSA value is live;
        //   * register assignment — safe because the operand's interval was
        //     extended to the consumer position via the folded_index links
        //     (unless the extension is disabled: CCC_NO_FOLDED_INDEX_LIVENESS
        //     removes the guarantee, so reg-homed operands revert to
        //     refused);
        //   * accumulator-located (immediately-consumed) values — NOT
        //     readable: the producer leaves the value in %rax for the
        //     ADJACENT consumer only (store_rax_to skips the home store and
        //     slot assignment skips the slot), so at the replay distance
        //     there is no register, no slot and (after the replay's
        //     invalidate_acc) no cache entry — reading one would ICE or, if
        //     a slot was speculatively assigned, silently load a
        //     never-written slot. The canonical case: a widening Cast
        //     feeding a Cmp whose Select consumer is not adjacent
        //     (io_uring kbuf io_ring_buffers_peek: `Cast U16→U64` → `Cmp
        //     Ugt` → intervening `Cast U64→U16` → `Select`) — the Cmp is
        //     replay-deferred and its zext operand becomes unreachable.
        //     Prune the replay: the Cmp then emits at its own position,
        //     where the adjacency contract holds and the acc-cache read is
        //     valid;
        //   * neither — safe only when the allocator will hand the value a
        //     spill slot (every non-never-materialized value gets one).
        //     never-materialized values have no home at all: reading one at
        //     the replay would consume stale register/slot state — prune.

        // ── Replay-family emission-gap audit (home soundness) ───────────────
        //
        // A register-homed replay operand was historically declared
        // readable on the strength of the folded-index interval extension:
        // "live at the consumer ⇒ the home survives". That implication is
        // FALSE when a coalesce sibling sharing the register is DEFINED
        // inside the emission gap. The RA's latch/phi-web exemptions
        // deliberately allow a Select result and its loop-carried
        // accumulator to share one register (the latch copy IS the value
        // transition), so the select's own cmov legitimately overwrites
        // the shared home while the accumulator is still live for a LATER
        // consumer — a second select re-emitting the compare reads the
        // operand AFTER the sibling's definition. The read then panics
        // ("no register, stack slot, Copy, or GlobalAddr definition") or,
        // where a def-chain chase happens to succeed, silently compares
        // the WRONG value (kernel 6.18.50 kernel/irq/affinity.c
        // get_pcore_mask: {v2345, v237} shared r15; the second min/max
        // select's replay died on the first select's cmov). Calls in the
        // gap invalidate caller-saved homes the same way (Phase-2b spans
        // normally cover call-crossing values; the check stays as local,
        // cheap belt-and-braces).
        //
        // The audit walks the gap positions recorded by the scan (see
        // CmpReplayScan::replay_gaps) and prunes any record whose
        // register-homed operand can be re-written inside the gap; the Cmp
        // then materializes its boolean at its own position — always
        // correct, one instruction more. Sibling "definitions" are
        // over-approximated: a gap instruction's DEST counts even when its
        // emission is itself skipped (a replayed Cmp) — over-pruning only
        // loses the optimization, never correctness. RA interference makes
        // a non-exemption sibling def inside the gap impossible (V live at
        // the consumer spans the whole gap), so the check fires exactly on
        // the exemption-granted shapes it exists for.
        let reg_def_sites: crate::common::fx_hash::FxHashMap<u32, Vec<(usize, usize)>> = {
            let mut sites: crate::common::fx_hash::FxHashMap<u32, Vec<(usize, usize)>> =
                crate::common::fx_hash::FxHashMap::default();
            for (bi, block) in func.blocks.iter().enumerate() {
                for (ii, inst) in block.instructions.iter().enumerate() {
                    if let Some(d) = inst.dest() {
                        sites.entry(d.0).or_default().push((bi, ii));
                    }
                }
            }
            sites
        };
        let home_invalidated_in_gap = |op: &Operand, gap: Option<&(usize, usize, usize)>| -> bool {
            let (Operand::Value(v), Some(&(bi, ci, li))) = (op, gap) else {
                return false;
            };
            let Some(&phys) = self.reg_assignments.get(&v.0) else {
                // Slot-homed or homeless: the readability closures
                // above already decided those.
                return false;
            };
            // (a) Call in the gap on a caller-saved home. The
            // callee-saved GPR bank is PhysReg 1..=6 (rbx, r12-r15,
            // rbp); every other allocatable bank — r8-r11/rdi/rsi/rdx,
            // XMM 20..=33, APX EGPR 40..=55 — is caller-saved.
            if !(1..=6).contains(&phys.0) {
                if let Some(block) = func.blocks.get(bi) {
                    if let Some(mid) = block.instructions.get(ci + 1..li) {
                        for inst in mid {
                            if matches!(
                                inst,
                                crate::ir::reexports::Instruction::Call { .. }
                                    | crate::ir::reexports::Instruction::InlineAsm { .. }
                            ) {
                                return true;
                            }
                        }
                    }
                }
            }
            // (b) A coalesce sibling sharing this register is defined
            // inside the gap: its home write (definition, cmov,
            // in-place compute) evicts every live sharer.
            if let Some(sharers) = self.home_sharers.get(&phys.0) {
                for &w in sharers {
                    if w == v.0 {
                        continue;
                    }
                    if reg_def_sites.get(&w).is_some_and(|sites| {
                        sites.iter().any(|&(b, i)| b == bi && i > ci && i < li)
                    }) {
                        return true;
                    }
                }
            }
            false
        };
        // Folded-index extension off (debug knob): drop every replay record
        // up front. The readability closures below consult `ext_active`
        // per-operand, but the veto must mirror the file's convention —
        // with the extension off no replay is trustworthy, so prune-all
        // here; the downstream loops become no-ops over the cleared maps.
        if self.state.ra_config.no_folded_index_liveness {
            self.cmp_replay.clear();
            self.cmp_replay_multi.clear();
            self.fp_select_cmps.clear();
            self.demorgan_branch.clear();
        }
        {
            let ext_active = !self.state.ra_config.no_folded_index_liveness;
            // The RA-verified accumulator assignments: single-use values
            // whose consumer is the immediately following instruction.
            // These are exactly the values stack layout will give an
            // `ExplicitLocation::Accumulator` (no home store). A register
            // home still wins (checked first below), so only the
            // register-less subset is refused.
            let acc_no_home: crate::common::fx_hash::FxHashSet<u32> =
                accumulator_assignments.iter().map(|a| a.value_id).collect();
            let mut prune: Vec<u32> = Vec::new();
            for (cdest, (_op, lhs, rhs, _ty)) in self.cmp_replay.iter() {
                let readable = |op: &Operand| -> bool {
                    match op {
                        Operand::Const(_) => true,
                        Operand::Value(v) => {
                            if self.state.get_slot(v.0).is_some() {
                                return true;
                            }
                            if self.reg_assignments.contains_key(&v.0) {
                                return ext_active;
                            }
                            if acc_no_home.contains(&v.0) {
                                return false;
                            }
                            // No slot, no register home, not an
                            // accumulator assignment: the value has NO
                            // readable location at the replay position,
                            // which sits far from its def. The
                            // historical fall-through trusted "every
                            // non-never-materialized value gets a spill
                            // slot" — false for skip-set members the RA
                            // refused an accumulator assignment and
                            // never spilled (loop_rotate_pressure_gate:
                            // an inlined recurrence's exit value reached
                            // the replayed compare through exactly this
                            // hole and the cmov read a reused register).
                            // Prune: the Cmp materializes its boolean at
                            // its own position, which is always correct.
                            false
                        }
                    }
                };
                if !readable(lhs) || !readable(rhs) {
                    prune.push(*cdest);
                    continue;
                }
                // Register-homed operands that survived the readability
                // closure still need the gap audit: a coalesce sibling
                // defined between the Cmp and the last consumer rewrites
                // the shared home out from under the replay.
                let gap = self.cmp_replay_gaps.get(cdest);
                if home_invalidated_in_gap(lhs, gap) || home_invalidated_in_gap(rhs, gap) {
                    if std::env::var_os("LCCC_DEBUG_REPLAY").is_some() {
                        lccc::cli::stderr_line(format_args!(
                            "[replay] gap-audit prune cdest={cdest} (home rewrite in gap)"
                        ));
                    }
                    prune.push(*cdest);
                }
            }
            for d in prune {
                self.cmp_replay.remove(&d);
                self.cmp_replay_multi.remove(&d);
            }
            // ── FP-SELECT post-RA prune (S05) ───────────────────────────────
            // Same readability contract as the replay prune above: a select
            // can re-derive the blend mask only if both operands are still
            // readable at the select position (Const, pre-existing slot,
            // register home with the folded-index extension active, or a
            // materialized slot; accumulator-only and never-materialized
            // operands are out). Non-readable → the entry is dropped: the
            // Cmp then materializes its boolean at its own position and the
            // select uses the ordinary materialized path (sound, no blend).
            {
                let ext_active = !self.state.ra_config.no_folded_index_liveness;
                let acc_no_home: crate::common::fx_hash::FxHashSet<u32> =
                    accumulator_assignments.iter().map(|a| a.value_id).collect();
                let mut prune_fp: Vec<u32> = Vec::new();
                for (cdest, (_op, lhs, rhs, _ty)) in self.fp_select_cmps.iter() {
                    let readable = |op: &Operand| -> bool {
                        match op {
                            Operand::Const(_) => true,
                            Operand::Value(v) => {
                                if self.state.get_slot(v.0).is_some() {
                                    return true;
                                }
                                if self.reg_assignments.contains_key(&v.0) {
                                    return ext_active;
                                }
                                if acc_no_home.contains(&v.0) {
                                    return false;
                                }
                                !self.state.never_materialized_values.contains(&v.0)
                            }
                        }
                    };
                    if !readable(lhs) || !readable(rhs) {
                        prune_fp.push(*cdest);
                        continue;
                    }
                    // Same gap audit as the integer replay: the blend
                    // re-derivation reads the Cmp operands at the select
                    // position, so a home rewrite inside the gap
                    // (coalesce sibling / call) invalidates the record.
                    let gap = self.cmp_replay_gaps.get(cdest);
                    if home_invalidated_in_gap(lhs, gap) || home_invalidated_in_gap(rhs, gap) {
                        prune_fp.push(*cdest);
                    }
                }
                for d in prune_fp {
                    self.fp_select_cmps.remove(&d);
                }
            }
        }

        // MachInst loop-body profitability gate.
        //
        // History: the original limit (32) existed because ONE spilled value
        // in a register-only position replayed the whole buffered window
        // through the accumulator text path — in a large loop body that was
        // both a size and a ~3% runtime regression on gzip. The window
        // register allocator (machinst_alloc.rs) removed that cliff: spilled
        // values now get window scratch registers with SSA-exact reloads
        // and stores, and the two forced-loop conformance failures that
        // motivated the gate (ra09_selfop_xor, range_check_fold) pass with
        // the gate unlimited. The default is therefore a generous sanity
        // bound (not a profitability decision): effectively "loops allowed",
        // still overridable for bisects via CCC_MI_MAX_LOOP_INSTS.
        let max_loop_insts = self.state.ra_config.mi_max_loop_insts;
        let loop_insts = cached_liveness
            .as_ref()
            .map(|liveness| {
                func.blocks
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| {
                        liveness.block_loop_depth.get(*index).copied().unwrap_or(0) > 0
                    })
                    .map(|(_, block)| block.instructions.len() + 1)
                    .sum::<usize>()
            })
            .unwrap_or(0);
        // Diagnostic knob (2026-09-02, kernel-boot zstd hunt): comma-separated
        // name substrings; functions matching any of them are forced onto the
        // classic backend. Lets a miscompiled function be bisected without
        // touching the source (source edits perturb layout and flip layout-
        // sensitive miscompiles on/off).
        let fn_disable = self.state.ra_config.mi_fn_disable.clone();
        let fn_disabled = !fn_disable.is_empty()
            && fn_disable
                .split(',')
                .any(|pat| !pat.is_empty() && func.name.contains(pat));
        // Inverse diagnostic knob: force MachInst ON for matching functions
        // even under CCC_NO_MACHINST=1. Combined with an otherwise-classic
        // build, a FAIL introduced by forcing exactly one function proves that
        // function's own MachInst codegen is the miscompile (layout
        // coincidences cannot create a bug when only one function changes).
        // CCC_MI_ALL_CLASSIC gives an all-classic baseline WITHOUT the
        // CCC_NO_MACHINST side effects (it only zeroes the per-function gate,
        // so a CCC_MI_FN_FORCE'd function still flows through the MachInst
        // emitter, and the MachInst-incompatible peephole phase stays off).
        let all_classic = self.state.ra_config.mi_all_classic;
        let fn_force = self.state.ra_config.mi_fn_force.clone();
        let fn_forced = !fn_force.is_empty()
            && fn_force
                .split(',')
                .any(|pat| !pat.is_empty() && func.name.contains(pat));
        self.machinst_function_enabled = (self.machinst_enabled
            && !all_classic
            && (loop_insts <= max_loop_insts || self.state.ra_config.mi_force_loops)
            && !fn_disabled)
            || fn_forced;
        if self.state.ra_config.mi_debug {
            lccc::cli::stderr_line(format_args!(
                "[MI-PROFIT] fn={} loop_insts={} limit={} enabled={} fn_disabled={} fn_forced={}",
                func.name,
                loop_insts,
                max_loop_insts,
                self.machinst_function_enabled,
                fn_disabled,
                fn_forced
            ));
        }

        // W2 Load->Cast fold (2026-08-10): when a Load's result is used
        // EXACTLY ONCE and that sole use is an ADJACENT Cast whose
        // zero-extension is already provided by the load opcode
        // (movzbl/movzwl write a fully zero-extended 32-bit register;
        // movl zero-extends to 64), AND the cast's dest holds a GPR
        // register, the load targets that register directly and the cast
        // emits nothing. Removes the `movzbl (%p),%rX; mov %rX,%rYd`
        // staging pair — 33% of gzip-9 cycles sat in that pattern in
        // longest_match.
        //
        // SOUNDNESS (debugged 2026-08-10 on simd_crc_adler):
        // (a) runs AFTER regalloc so reg_assignments is THIS function's;
        // (b) ADJACENCY: the cast must immediately follow the load, so no
        //     program point exists between them;
        // (c) REGISTER-FREE-AT-LOAD: no OTHER value assigned to the cast
        //     dest's register may have a live interval covering the load
        //     point — otherwise the early load clobbers a value still
        //     needed (the simd_crc_adler corruption: fold loaded into r13
        //     which still held a value consumed by the next instruction).
        // use_counts includes terminator uses, so "exactly one use" is
        // faithful; the load's dest keeps its own (now never-written)
        // home, which nothing reads.
        let mut cast_by_src: FxHashMap<u32, (Value, IrType, IrType)> = FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::Cast {
                    dest,
                    src: Operand::Value(sv),
                    from_ty,
                    to_ty,
                } = inst
                {
                    cast_by_src.entry(sv.0).or_insert((*dest, *from_ty, *to_ty));
                }
            }
        }
        let mut lcf: FxHashMap<u32, (PhysReg, u32)> = FxHashMap::default();
        let mut fcd: FxHashSet<u32> = FxHashSet::default();
        if !self.state.ra_config.no_load_cast_fold {
            // Program-point numbering matching liveness.rs (1 per
            // instruction + 1 per terminator, in block order).
            let intervals: Vec<(u32, u32, u32)> = cached_liveness
                .as_ref()
                .map(|l| {
                    l.intervals
                        .iter()
                        .map(|iv| (iv.value_id, iv.start, iv.end))
                        .collect()
                })
                .unwrap_or_default();
            let mut pp: u32 = 0;
            for block in &func.blocks {
                let insts = &block.instructions;
                for ii in 0..insts.len() {
                    let load_pp = pp;
                    if let Instruction::Load {
                        dest,
                        ty,
                        seg_override,
                        ..
                    } = &insts[ii]
                    {
                        let ok_ty =
                            matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::I32)
                                && *seg_override == AddressSpace::Default;
                        let single_use =
                            self.value_use_counts.get(&dest.0).copied().unwrap_or(0) == 1;
                        let adjacent_cast = matches!(
                            insts.get(ii + 1),
                            Some(Instruction::Cast {
                                src: Operand::Value(sv),
                                ..
                            }) if sv.0 == dest.0
                        );
                        // The firing fold emits the TYPE-based opcode
                        // (movslq for I32; the width table below only admits
                        // sign-extending I32 casts), independent of the
                        // needs-sext convention - the convention no longer
                        // marks widening-cast sources (casts extend
                        // themselves), and gating on it here silently killed
                        // every I32 load+sext fold (movslq mem,%rax;
                        // movslq %eax,%rdx instead of movslq mem,%rdx).
                        if ok_ty && single_use && adjacent_cast {
                            if let Some((cd, from, to)) = cast_by_src.get(&dest.0) {
                                let width_ok = *from == *ty
                                    && matches!(
                                        (ty, to),
                                        (IrType::U8, IrType::I32)
                                            | (IrType::U8, IrType::U32)
                                            | (IrType::U8, IrType::I64)
                                            | (IrType::U8, IrType::U64)
                                            | (IrType::U16, IrType::I32)
                                            | (IrType::U16, IrType::U32)
                                            | (IrType::U16, IrType::I64)
                                            | (IrType::U16, IrType::U64)
                                            | (IrType::U32, IrType::I32)
                                            | (IrType::U32, IrType::U32)
                                            | (IrType::U32, IrType::I64)
                                            | (IrType::U32, IrType::U64)
                                            | (IrType::I32, IrType::I64)
                                            | (IrType::I32, IrType::U64)
                                    );
                                if width_ok {
                                    if let Some(reg) = self.reg_assignments.get(&cd.0).copied() {
                                        if !is_xmm_reg(reg) {
                                            // Register-free-at-load guard (RA-05:
                                            // segment-aware). Folding loads the
                                            // cast dest's register at `load_pp`;
                                            // any OTHER value that is genuinely
                                            // live there and shares that register
                                            // would be clobbered. Segment-shared
                                            // partners are dead at `load_pp` by
                                            // construction (that is why the scan
                                            // let them share), so the test uses
                                            // hole-aware pieces: a fat-interval
                                            // test refused the fold whenever ANY
                                            // holder's hull covered the load,
                                            // re-introducing the load→rax→reg
                                            // staging the fold exists to delete
                                            // (adler32 DO8: `movzbl (%rbp),%eax;
                                            // movq %rax,%r12` per byte). Values
                                            // WITHOUT segment data keep the
                                            // conservative fat test.
                                            let mut seg_conflict = false;
                                            'outer: for seg in cached_liveness
                                                .iter()
                                                .flat_map(|l| l.segments.iter())
                                            {
                                                if seg.value_id == cd.0
                                                    || !(seg.start <= load_pp && load_pp <= seg.end)
                                                {
                                                    continue;
                                                }
                                                if let Some(&r) =
                                                    self.reg_assignments.get(&seg.value_id)
                                                {
                                                    if r == reg {
                                                        seg_conflict = true;
                                                        break 'outer;
                                                    }
                                                }
                                            }
                                            // Conservative fallback: any assigned
                                            // value whose FAT hull covers the
                                            // load and that never appears in the
                                            // segment list still blocks the fold.
                                            let mut fat_conflict = false;
                                            for &(vid, s, e) in &intervals {
                                                if vid != cd.0 && s <= load_pp && load_pp <= e {
                                                    if let Some(&r) = self.reg_assignments.get(&vid)
                                                    {
                                                        if r == reg
                                                            && !cached_liveness
                                                                .as_ref()
                                                                .is_some_and(|l| {
                                                                    l.segments.iter().any(|sg| {
                                                                        sg.value_id == vid
                                                                    })
                                                                })
                                                        {
                                                            fat_conflict = true;
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                            if !seg_conflict && !fat_conflict {
                                                lcf.insert(dest.0, (reg, cd.0));
                                                fcd.insert(cd.0);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    pp += 1;
                }
                pp += 1; // terminator
            }
            if self.state.ra_config.debug_load_cast_fold && !lcf.is_empty() {
                lccc::cli::stderr_line(format_args!(
                    "[LOAD-CAST-FOLD] fn={} folds={} (candidates; each fires only if its load takes a redirecting path)",
                    func.name,
                    lcf.len()
                ));
            }
            if self.state.ra_config.no_load_cast_fold {
                lcf.clear();
                fcd.clear();
            }
        }
        self.load_cast_fold = lcf;
        self.folded_cast_dests = fcd;
        // FPO (RSP mode): callee saves are movq'd into the frame at offsets -8..-N*8
        // from the virtual rbp. callee_save_reserve shifts local slots below them.
        // RBP (push mode): pushes go BEFORE subq and are at -8(%rbp)..-N*8(%rbp).
        // Local slots are within the subq frame starting at -(N*8+first_slot)(%rbp).
        // For non-variadic RBP functions, no reserve is needed because the subq frame
        // starts below the push area. For variadic functions, the register save area
        // is added to `space` separately.
        // Reserve exactly the callee-save area: the saves occupy offsets
        // -8 .. -(N*8) from the virtual rbp, i.e. bytes [-(N*8), 0).
        // Every slot address is produced by the `assign_slot` closure below
        // as `-new_space` with `new_space >= space + alloc`, so a slot covers
        // [-new_space, -space). All address-producing callers pass
        // `space >= initial_offset` (non_local_space starts there and only
        // grows; the deferred Tier 3 mapping uses `aligned_nls + offset` with
        // aligned_nls >= non_local_space; Phase 2b / varargs / vector-ret
        // bump `space` before taking `-space`). Hence no slot can reach
        // [-(N*8), 0) and no padding is needed. The former `+ 8` pad dated
        // from a Tier 3 mapping that no longer exists; it cost 8-16 bytes of
        // stack and a `subq` in every calling function with callee saves
        // (GCC: `pushq %rbx; ...; call; ...; popq %rbx`, no `subq`).
        let ms_abi =
            func.calling_convention == crate::common::types::CallingConvention::MicrosoftX64;
        if ms_abi {
            // These are scratch homes under SysV; MS entry must preserve them
            // even across calls to SysV functions and string-copy expansion.
            self.used_callee_saved.extend([PhysReg(14), PhysReg(15)]);
        }
        let n_callee = self.used_callee_saved.len() as i64;
        let callee_save_reserve = if ms_abi && !self.no_sse {
            ((n_callee * 8 + 15) & !15) + 160
        } else {
            n_callee * 8
        };
        // Capture before `self.state` is mutably borrowed by the layout closure.
        let fpo = self.state.omit_frame_pointer;
        self.state.ra_accumulator_values =
            accumulator_assignments.iter().map(|a| a.value_id).collect();
        // Liveness snapshot for the post-slot replay home-collision veto
        // (see replay_span_home_collision): cached_liveness is moved into
        // calculate_stack_space_common below, while the veto must run after
        // it — slots, including coalesced webs, are final only then.
        // Snapshotted only when a replay-family record exists, so functions
        // without one pay nothing.
        let mut collision_liv = ReplayLivSnapshot {
            starts: Vec::new(),
            segments: Vec::new(),
            intervals: Vec::new(),
        };
        if !(self.cmp_replay.is_empty()
            && self.fp_select_cmps.is_empty()
            && self.demorgan_branch.is_empty())
        {
            if let Some(l) = cached_liveness.as_ref() {
                collision_liv.starts = l.block_starts.clone();
                collision_liv.segments = l.segments.clone();
                collision_liv.intervals = l.intervals.clone();
            }
        }
        let mut space = calculate_stack_space_common(
            &mut self.state,
            func,
            callee_save_reserve,
            |space, alloc_size, align| {
                let end = frame_slot_end(space, alloc_size, align, fpo);
                (-end, end)
            },
            &reg_assigned,
            // Dead-param-alloca stability must see the SAME callee-saved
            // file the allocator drew from: in FPO mode rbp(6) is a
            // perfectly stable param home (pushed in the prologue,
            // survives calls; callee_base above is WITH_RBP). Passing the
            // 5-reg list here kept the dead slot plus the entry store for
            // every rbp-homed parameter.
            if fpo {
                &X86_CALLEE_SAVED_WITH_RBP
            } else {
                &X86_CALLEE_SAVED
            },
            cached_liveness,
        );

        // ── Causal stack-slot census (SPILL-01) ─────────────────────────
        // Runs here because this is the first point where all three inputs are
        // final and mutually consistent: the allocator's candidate set
        // (`ra_eligible`) and assignment map (`reg_assigned`), and the frame
        // layout (`self.state.value_locations`, `space`).  Purely
        // observational — it never mutates codegen state.
        if crate::backend::stack_layout::slot_census_enabled() {
            // `src/backend/x86` IS the x86-64 backend: `Target::I686` has its
            // own backend (`src/backend/i686`).  The width is therefore a
            // property of this file rather than of whatever target the driver
            // last selected, and saying so explicitly is the point -- the
            // census classifies types with the allocator's own
            // `is_non_gpr_type(ty, is_32bit)`, so a census computed from a
            // different width than the allocator used would attribute causes
            // that are simply wrong.  The assert makes that unrepresentable
            // instead of merely unlikely.
            let census_is_32bit = false;
            debug_assert_eq!(
                census_is_32bit,
                crate::common::types::target_is_32bit(),
                "x86-64 backend census running under a 32-bit target: the \
                 census would classify types at the wrong width"
            );
            let entries = crate::backend::stack_layout::build_slot_census(
                func,
                &self.state,
                &ra_eligible,
                &reg_assigned,
                census_is_32bit,
            );
            crate::backend::stack_layout::emit_slot_census(
                func,
                space,
                if fpo { "rsp" } else { "rbp" },
                self.used_callee_saved.len(),
                &entries,
            );
        }

        // ── REPLAY home-collision veto (pr27285) ─────────────────
        // Post-slot companion to the readability prunes above: a definition
        // strictly between the Cmp and the last consumer that writes a
        // replayed operand's register home or slot makes the later replay
        // read clobbered state (see replay_span_home_collision). Runs here —
        // after the tiered slot allocator — because coalesced slot webs only
        // exist now; register homes were already final at the earlier prune.
        // Pruning falls back to the always-correct materialized-boolean path.
        let mut collision_tables = ReplayCollisionTables {
            def_points: FxHashMap::default(),
            slot_of: FxHashMap::default(),
            slot_members: FxHashMap::default(),
        };
        for (bi, block) in func.blocks.iter().enumerate() {
            for (ii, inst) in block.instructions.iter().enumerate() {
                if let Some(d) = inst.dest() {
                    collision_tables
                        .def_points
                        .entry(d.0)
                        .or_default()
                        .push((bi, ii));
                }
                // Inline-asm outputs define values but Instruction::dest
                // omits them; an in-span asm def of a sharer collides.
                if let Instruction::InlineAsm { outputs, .. } = inst {
                    for (_, v, _) in outputs {
                        collision_tables
                            .def_points
                            .entry(v.0)
                            .or_default()
                            .push((bi, ii));
                    }
                }
            }
        }
        let all_values: Vec<u32> = collision_tables.def_points.keys().copied().collect();
        for v in all_values {
            if let Some(slot) = self.state.get_slot(v) {
                collision_tables.slot_of.insert(v, slot.0);
                collision_tables
                    .slot_members
                    .entry(slot.0)
                    .or_default()
                    .push(v);
            }
        }
        let func_name: &str = &func.name;
        // Integer replay records surviving the readability prune.
        {
            let mut prune: Vec<u32> = Vec::new();
            for (cdest, (_op, lhs, rhs, _ty)) in self.cmp_replay.iter() {
                let cmp_pos: Option<(usize, usize)> = match collision_tables.def_points.get(cdest) {
                    Some(v) if v.len() == 1 => Some(v[0]),
                    _ => None,
                };
                let Some((cb, ci)) = cmp_pos else {
                    prune.push(*cdest);
                    continue;
                };
                if !matches!(
                    func.blocks[cb].instructions.get(ci),
                    Some(Instruction::Cmp { .. })
                ) {
                    prune.push(*cdest);
                    continue;
                }
                let block = &func.blocks[cb];
                let mut select_count: usize = 0;
                let mut last_select: Option<(usize, u32)> = None;
                for (ii, inst) in block.instructions.iter().enumerate() {
                    if let Instruction::Select {
                        dest,
                        cond: Operand::Value(v),
                        ..
                    } = inst
                    {
                        if v.0 == *cdest {
                            select_count += 1;
                            last_select = Some((ii, dest.0));
                        }
                    }
                }
                let term_consumer = matches!(
                    &block.terminator,
                    Terminator::CondBranch {
                        cond: Operand::Value(v),
                        ..
                    } if v.0 == *cdest
                );
                let expected = self.cmp_replay_multi.get(cdest).copied().unwrap_or(1) as usize;
                let found = select_count + usize::from(term_consumer);
                if found != expected || found == 0 {
                    // Inconsistent with the scan: fail closed.
                    prune.push(*cdest);
                    continue;
                }
                let mut exclude_values = FxHashSet::default();
                let span_end: (usize, Option<usize>) = if term_consumer {
                    (cb, None)
                } else if let Some((li, ld)) = last_select {
                    // The last Select replays before writing its home.
                    exclude_values.insert(ld);
                    (cb, Some(li))
                } else {
                    prune.push(*cdest);
                    continue;
                };
                let mut operands: Vec<u32> = Vec::new();
                for op in [lhs, rhs] {
                    if let Operand::Value(v) = op {
                        operands.push(v.0);
                    }
                }
                let span = ReplayCheckSpan {
                    operands: &operands,
                    start: (cb, ci),
                    end: span_end,
                    exclude_values: &exclude_values,
                };
                if replay_span_home_collision(
                    &collision_tables,
                    &self.reg_assignments,
                    &self.home_sharers,
                    &collision_liv,
                    func_name,
                    &span,
                ) {
                    prune.push(*cdest);
                }
            }
            for d in prune {
                self.cmp_replay.remove(&d);
                self.cmp_replay_multi.remove(&d);
            }
        }
        // FP-select records surviving the readability prune (single Select
        // consumer by construction; branches never take fp_select).
        {
            let mut prune_fp: Vec<u32> = Vec::new();
            for (cdest, (_op, lhs, rhs, _ty)) in self.fp_select_cmps.iter() {
                let cmp_pos: Option<(usize, usize)> = match collision_tables.def_points.get(cdest) {
                    Some(v) if v.len() == 1 => Some(v[0]),
                    _ => None,
                };
                let Some((cb, ci)) = cmp_pos else {
                    prune_fp.push(*cdest);
                    continue;
                };
                if !matches!(
                    func.blocks[cb].instructions.get(ci),
                    Some(Instruction::Cmp { .. })
                ) {
                    prune_fp.push(*cdest);
                    continue;
                }
                let mut consumer: Option<(usize, u32)> = None;
                let mut consumer_count: usize = 0;
                for (ii, inst) in func.blocks[cb].instructions.iter().enumerate() {
                    if let Instruction::Select {
                        dest,
                        cond: Operand::Value(v),
                        ..
                    } = inst
                    {
                        if v.0 == *cdest {
                            consumer_count += 1;
                            consumer = Some((ii, dest.0));
                        }
                    }
                }
                let Some((sel_idx, sel_dest)) = consumer else {
                    prune_fp.push(*cdest);
                    continue;
                };
                if consumer_count != 1 {
                    prune_fp.push(*cdest);
                    continue;
                }
                let mut exclude_values = FxHashSet::default();
                exclude_values.insert(sel_dest);
                let mut operands: Vec<u32> = Vec::new();
                for op in [lhs, rhs] {
                    if let Operand::Value(v) = op {
                        operands.push(v.0);
                    }
                }
                let span = ReplayCheckSpan {
                    operands: &operands,
                    start: (cb, ci),
                    end: (cb, Some(sel_idx)),
                    exclude_values: &exclude_values,
                };
                if replay_span_home_collision(
                    &collision_tables,
                    &self.reg_assignments,
                    &self.home_sharers,
                    &collision_liv,
                    func_name,
                    &span,
                ) {
                    prune_fp.push(*cdest);
                }
            }
            for d in prune_fp {
                self.fp_select_cmps.remove(&d);
            }
        }

        // ── DE MORGAN post-slot-assignment prune ────────────────────────
        // Same readability contract as the compare-replay prune above
        // (Const, slot, register home with the folded-index extension
        // active; accumulator-only and homeless operands are out), but
        // positioned AFTER calculate_stack_space_common: the tiered slot
        // allocator runs there, so a value that WILL be slot-homed reads
        // as homeless at the earlier prune point (lz4's match-length
        // And: both Cmp operands are tier-spilled AFTER the replay
        // prune, and pruning here instead of there is the difference
        // between cmp;jcc;cmp;jcc and setcc+andl). Survivors populate
        // the skip set (the And/Or + both Cmp dests emit nothing at
        // their own positions); pruned entries fall back to the
        // ordinary materialize-the-booleans path. The operand links
        // were already consumed by the RA above — the prune only
        // affects emission, so a retained link for a pruned entry only
        // over-constrains the allocator, never under-constrains.
        if !self.demorgan_branch.is_empty() {
            let ext_active = !self.state.ra_config.no_folded_index_liveness;
            let acc_no_home: crate::common::fx_hash::FxHashSet<u32> =
                accumulator_assignments.iter().map(|a| a.value_id).collect();
            let debug = super::comparison::demorgan_debug_enabled();
            let mut prune_dm: Vec<u32> = Vec::new();
            for (andor_id, rec) in self.demorgan_branch.iter() {
                let readable = |op: &Operand| -> bool {
                    match op {
                        Operand::Const(_) => true,
                        Operand::Value(v) => {
                            if self.state.get_slot(v.0).is_some() {
                                return true;
                            }
                            if self.reg_assignments.contains_key(&v.0) {
                                return ext_active;
                            }
                            if acc_no_home.contains(&v.0) {
                                return false;
                            }
                            false
                        }
                    }
                };
                let ops = [&rec.a.1, &rec.a.2, &rec.b.1, &rec.b.2];
                if debug {
                    let homes: Vec<String> = ops
                        .iter()
                        .map(|op| match op {
                            Operand::Const(_) => "const".to_string(),
                            Operand::Value(v) => {
                                if self.state.get_slot(v.0).is_some() {
                                    format!("v{}:slot", v.0)
                                } else if self.reg_assignments.contains_key(&v.0) {
                                    format!("v{}:reg", v.0)
                                } else {
                                    format!("v{}:none", v.0)
                                }
                            }
                        })
                        .collect();
                    lccc::cli::stderr_line(format_args!(
                        "[demorgan] prune-check andor={} homes=[{}]",
                        andor_id,
                        homes.join(", ")
                    ));
                }
                // NOTE: skipped defs (the And/Or, its passthru, both Cmps)
                // need NO accumulator-homing refusal. The accumulator
                // assignment is not an emission path — it only tells slot
                // assignment the value needs no home (it passes through
                // %rax between adjacent def/use, set at def emission via
                // the acc cache). A skipped def never emits, so it never
                // sets an acc entry; its only reader is skipped (branch
                // replays, passthru skipped) or is the branch itself.
                // Only the OPERAND readability above matters (an acc-only
                // operand has no readable home at the replay distance).
                // The gap audit applies per-Cmp: cmpA's operands must
                // survive from cmpA to the terminator, cmpB's from cmpB.
                let gap_a = self.cmp_replay_gaps.get(&rec.cmp_dests[0]);
                let gap_b = self.cmp_replay_gaps.get(&rec.cmp_dests[1]);
                if ops.iter().any(|op| !readable(op))
                    || home_invalidated_in_gap(&rec.a.1, gap_a)
                    || home_invalidated_in_gap(&rec.a.2, gap_a)
                    || home_invalidated_in_gap(&rec.b.1, gap_b)
                    || home_invalidated_in_gap(&rec.b.2, gap_b)
                {
                    if debug {
                        lccc::cli::stderr_line(format_args!("[demorgan] prune andor={}", andor_id));
                    }
                    prune_dm.push(*andor_id);
                    continue;
                }
                // Home-collision veto (same pr27285 class as cmp_replay):
                // the terminator replays both comparisons, re-reading all
                // four operands there. The span runs from the earlier Cmp
                // to the block terminator; the skipped defs (both Cmps,
                // the And/Or, its passthru) emit nothing and are excluded.
                let c0 = collision_tables.def_points.get(&rec.cmp_dests[0]);
                let c1 = collision_tables.def_points.get(&rec.cmp_dests[1]);
                let collides = match (c0, c1) {
                    (Some(a), Some(b)) if a.len() == 1 && b.len() == 1 && a[0].0 == b[0].0 => {
                        let (cb, start) = (a[0].0, a[0].1.min(b[0].1));
                        let mut excludes = FxHashSet::default();
                        excludes.insert(*andor_id);
                        excludes.insert(rec.binop_id);
                        excludes.insert(rec.cmp_dests[0]);
                        excludes.insert(rec.cmp_dests[1]);
                        if let Some(p) = rec.passthru {
                            excludes.insert(p);
                        }
                        let mut operands = Vec::new();
                        for op in [&rec.a.1, &rec.a.2, &rec.b.1, &rec.b.2] {
                            if let Operand::Value(v) = op {
                                operands.push(v.0);
                            }
                        }
                        let span = ReplayCheckSpan {
                            operands: &operands,
                            start: (cb, start),
                            end: (cb, None),
                            exclude_values: &excludes,
                        };
                        let func_name: &str = &func.name;
                        replay_span_home_collision(
                            &collision_tables,
                            &self.reg_assignments,
                            &self.home_sharers,
                            &collision_liv,
                            func_name,
                            &span,
                        )
                    }
                    // Inconsistent with the scan: fail closed.
                    _ => true,
                };
                if collides {
                    if debug {
                        lccc::cli::stderr_line(format_args!(
                            "[demorgan] prune andor={} (home collision)",
                            andor_id
                        ));
                    }
                    prune_dm.push(*andor_id);
                } else if debug {
                    lccc::cli::stderr_line(format_args!("[demorgan] survive andor={}", andor_id));
                }
            }
            for d in prune_dm {
                self.demorgan_branch.remove(&d);
            }
            self.demorgan_skip.clear();
            for (andor_id, rec) in self.demorgan_branch.iter() {
                self.demorgan_skip.insert(*andor_id);
                self.demorgan_skip.insert(rec.binop_id);
                self.demorgan_skip.insert(rec.cmp_dests[0]);
                self.demorgan_skip.insert(rec.cmp_dests[1]);
            }
        }

        // Allocate spill slots for Phase 2b caller-saved-spanning registers.
        self.caller_save_spill_slots.clear();
        self.caller_save_intervals.clear();
        for (&reg_id, spans) in &caller_save_spans {
            if !spans.is_empty() {
                space += 8;
                let slot = crate::backend::state::StackSlot(-space);
                self.caller_save_spill_slots.insert(reg_id, slot);
                self.caller_save_intervals.insert(reg_id, spans.clone());
            }
        }

        if func.is_variadic
            && func.calling_convention != crate::common::types::CallingConvention::MicrosoftX64
        {
            if self.no_sse {
                space += 48;
            } else {
                space += 176;
            }
            self.reg_save_area_offset = -space;
        }

        // `__builtin_apply_args` returns the arguments the function was
        // CALLED with, so they are captured at entry (see
        // `emit_apply_args_capture`); the builtin copies this block.
        self.apply_args_capture_offset = None;
        if super::intrinsics::function_saves_apply_args(func) {
            space = (space + 15) & !15;
            space += super::intrinsics::apply_args_block_bytes(self.no_sse);
            self.apply_args_capture_offset = Some(-space);
        }

        // A `%ymm0` / `%zmm0`-returned aggregate: the hidden return pointer
        // arrives in no register, so the callee homes it as the address of
        // this private buffer; the return sequence loads the buffer into the
        // register. 16-aligned like every vector slot (the frame base is
        // only 16-aligned, so the moves are the unaligned forms anyway).
        // Reserved only for a function that reads the pointer: one that
        // returns the vector as a value never does.
        self.vector_ret_buffer_bytes = crate::backend::call_abi::hidden_vector_return_bytes(
            func.uses_sret,
            &func.ret_eightbyte_classes,
        )
        .unwrap_or(0);
        self.vector_ret_buffer_offset = 0;
        if self.vector_ret_buffer_bytes > 0 && self.state.hidden_return_pointer_is_read(func) {
            space = (space + 15) & !15;
            space += self.vector_ret_buffer_bytes as i64;
            self.vector_ret_buffer_offset = -space;
        }

        // Callee-saved registers in a call-free leaf are already represented
        // by push/pop. If layout consumed no bytes beyond the callee-save
        // reserve, there are no local slots and no call-alignment obligation,
        // so a local frame is pure overhead. Functions with calls keep the
        // reserve: the frame-size rounding then adds exactly the bytes the
        // call-site 16-byte alignment needs (0 or 8), nothing more.
        if !func.is_variadic
            && !self.func_has_non_tail_calls
            && space == callee_save_reserve
            // Only GP saves are represented by pushes. Microsoft XMM6-15
            // homes still require real stack allocation, even in a leaf.
            && callee_save_reserve == n_callee * 8
            && !self.state.ra_config.no_empty_local_frame_elision
        {
            0
        } else {
            space
        }
    }

    /// Whether every reason `calculate_stack_space_impl` found for
    /// `func_has_calls` is a call site the emitter turns into a sibling call
    /// (`<epilogue>; jmp target`). The prediction is the emitter's own
    /// decision, from the same two predicates: the driver's per-block shape
    /// (`generation::sibcall_function_use_counts` + `sibcall_block_hint`;
    /// such sites always take the mature call path, never `CallTyped`) and
    /// the per-site ABI refusals (`sibcall_abi_admits`). Anything else that
    /// emits a `call` -- a non-tail site, a dynamic-TLS descriptor call, a
    /// 16-byte atomic's libatomic call, an `i128` helper (`__divti3`, ...)
    /// the body's integer operations may emit -- answers `false`.
    /// `emit_call_instruction_impl` asserts the prediction at every real
    /// call.
    fn every_call_is_sibling(&self, func: &IrFunction, has_i128_ops: bool) -> bool {
        if has_i128_ops {
            return false;
        }
        let Some(use_counts) = crate::backend::generation::sibcall_function_use_counts(
            func,
            &self.state.incoming_byval_slots,
        ) else {
            return false;
        };
        for block in &func.blocks {
            let hint = crate::backend::generation::sibcall_block_hint(block, &use_counts);
            for (idx, inst) in block.instructions.iter().enumerate() {
                // The site the driver arms, in the shape it matched.
                let converts = |info: &crate::ir::reexports::CallInfo| {
                    hint.as_ref().is_some_and(|h| {
                        h.instruction_index == idx
                            && self
                                .sibcall_abi_admits(info, h.skips_result_reload)
                                .is_some()
                    })
                };
                match inst {
                    Instruction::Call { func: name, info } => {
                        let inline_expanded =
                            crate::backend::generation::inline_memcpy_len(name, info).is_some()
                                || crate::backend::generation::x86_inline_memset_len(name, info)
                                    .is_some();
                        if !inline_expanded && !converts(info) {
                            return false;
                        }
                    }
                    Instruction::CallIndirect { info, .. } => {
                        if !converts(info) {
                            return false;
                        }
                    }
                    Instruction::GlobalAddr { name, .. }
                        if self.state.tls_symbols.contains(name)
                            && self.state.tls_model(name).is_dynamic() =>
                    {
                        return false;
                    }
                    Instruction::AtomicLoad { ty, .. }
                    | Instruction::AtomicStore { ty, .. }
                    | Instruction::AtomicRmw { ty, .. }
                    | Instruction::AtomicCmpxchg { ty, .. }
                        if matches!(ty, IrType::I128 | IrType::U128) =>
                    {
                        return false;
                    }
                    _ => {}
                }
            }
        }
        true
    }

    pub(super) fn aligned_frame_size_impl(&self, raw_space: i64) -> i64 {
        if self.state.omit_frame_pointer {
            // With frame pointer omission, there's no `push %rbp` to absorb the
            // 8-byte return address misalignment. The frame size must be ≡ 8 (mod 16)
            // so that RSP is 16-byte aligned at subsequent CALL instructions.
            // At function entry: RSP ≡ 8 (mod 16) due to the caller's CALL.
            // subq $(8 mod 16), %rsp → RSP ≡ 8 - 8 = 0 (mod 16) ✓
            fpo_frame_size(raw_space, self.func_has_non_tail_calls)
        } else {
            if raw_space <= 0 {
                // Frame-pointer path: `push %rbp` already realigns entry
                // %rsp ≡ 8 → ≡ 0 (mod 16); no pad needed.
                return 0;
            }
            (raw_space + 15) & !15
        }
    }

    /// The `# LCCC_RET_RDX` / `# LCCC_RET_RAX` markers: whether `ret`
    /// reads `%rdx` / `%rax` at all, for the late text peephole's GP
    /// liveness oracle (authoritative when present, tail-block inference
    /// otherwise).  `vector_ret_in_xmm0`: a GNU vector returned in
    /// `%xmm0`/`%ymm0`.
    fn emit_gp_return_liveness_markers(&mut self, func: &IrFunction, vector_ret_in_xmm0: bool) {
        // Publish whether `%rdx` is read by `ret` (a 128-bit or two-GP
        // eightbyte return) so the late text peephole's GP liveness oracle
        // (`liveness.rs`) need not infer it from the epilogue's tail block
        // (which any `%rdx` traffic — even a mere read — defeats, hiding
        // every `%rdx`-sourced coalescing opportunity). Same contract as the
        // XMM marker: authoritative when present, tail-block inference
        // otherwise. `%rax` stays unconditionally live (unchanged).
        //
        // Only 128-bit IR returns can keep `%rdx` live: plain `i128` (whose
        // classification is empty — it is not a struct) and two-register
        // structs/vectors (packed into `I128` by the lowering). A classified
        // non-`[Integer, Integer]` pair is shuffled out of `%rdx` before
        // every `ret` (see `returns.rs`), so it reads dead; anything
        // unclassifiable fails closed to live, as do naked functions.
        let ret_rdx_live = func.is_naked
            || matches!(func.return_type, IrType::I128 | IrType::U128)
                && (func.ret_eightbyte_classes.len() != 2
                    || func.ret_eightbyte_classes
                        == [EightbyteClass::Integer, EightbyteClass::Integer]);
        self.state.emit_fmt(format_args!(
            "    # LCCC_RET_RDX {}",
            u8::from(ret_rdx_live)
        ));

        // Publish whether `%rax` is read by `ret` AT ALL, so the late text
        // peephole's GP liveness oracle need not keep the accumulator
        // artificially live in void and FP-only functions. This is the
        // same contract as the RDX marker above, and it unlocks a large
        // copy-folding class: the RA's phi-convergence copies
        // (`movq %r9, %rax` feeding one byte store) were unconditionally
        // retained because RET_LIVE contains %rax and the text liveness
        // cannot see the C signature. Oracle evidence: gcc's g() for
        // `buf[i] = (uint8_t)(x >> 24)` stores `%dil` directly (4 insns)
        // where lccc kept movzbl + movq + movb (6 insns).
        //
        // %rax is read by `ret` for every INTEGER/POINTER return, every
        // in-register struct return (INTEGER class eightbytes land in the
        // accumulator), every MEMORY-class struct return (the sret
        // pointer must be returned in %rax per the SysV psABI), and
        // I128/U128 (low half). It is read by NOBODY for Void returns and
        // for pure-SSE / x87 returns (F32/F64/D32/D64 in %xmm0, F128 in
        // %st0). Naked functions fail closed (live), as with RDX.
        //
        // A GNU vector returned in `%xmm0`/`%ymm0` (`vector_ret_in_xmm0`:
        // the IR return type is the lowering's `Ptr`, the bytes travel in
        // the vector register, `returns.rs` never writes `%rax`) reads
        // `%rax` by nobody either; without this exemption every
        // `movq %rdi, %rax` the broadcast emitters stage survived into
        // the text (`splat_v32i`: 4 instructions, GCC 3).
        let ret_rax_live = func.is_naked
            || !vector_ret_in_xmm0
                && !func.ret_is_f128_sse
                && !matches!(
                    func.return_type,
                    IrType::Void
                        | IrType::F32
                        | IrType::F64
                        | IrType::D32
                        | IrType::D64
                        | IrType::F128
                );
        self.state.emit_fmt(format_args!(
            "    # LCCC_RET_RAX {}",
            u8::from(ret_rax_live)
        ));
    }

    /// The `# LCCC_VEX_LEGAL 1` marker: this function may be encoded with VEX
    /// (AVX1) instructions.  It is written only when the per-function ISA
    /// (`avx_enabled`) permits VEX and the function does not pin a legacy
    /// spelling (`function_pins_strict_recip_spelling`).  The late text
    /// peephole's legacy-to-VEX promotion (`vex_promote`) reads it.  Absence
    /// fails closed: SSE2-only code, naked functions, thunks and pinned
    /// kernels keep their legacy encodings.
    fn emit_vex_legal_marker(&mut self, func: &IrFunction) {
        if self.avx_enabled && !function_pins_strict_recip_spelling(func) {
            self.state.emit("    # LCCC_VEX_LEGAL 1");
        }
    }

    pub(super) fn emit_prologue_impl(&mut self, func: &IrFunction, frame_size: i64) {
        // The document buffer is shared by every function in the module, so the
        // huge-frame anchor is re-decided here rather than inherited.
        self.state.out.x86_rsp_anchor = None;
        self.current_return_type = func.return_type;
        self.func_ret_classes = func.ret_eightbyte_classes.clone();
        self.func_set_second_ret = false;
        self.func_ret_is_f128_sse = func.ret_is_f128_sse;
        if self.state.cf_protection_branch {
            self.state.emit("    endbr64");
        }

        // Variadic functions no longer force a frame pointer: va_start/va_arg
        // address the register save area and overflow area %rsp-relative via
        // the same slot_ref / emit_instr_*_rbp machinery (which adds the frame
        // size in FPO mode). The 16-byte reg-save slots only ever use
        // unaligned moves (movdqu/movsd), so no extra alignment is required.
        let omit_fp = self.state.omit_frame_pointer;
        let used_regs = self.used_callee_saved.clone();

        if omit_fp {
            // Frame-pointer-less prologue.
            // Use compact push/pop encoding for all saved registers (only
            // callee-saved registers appear here; Phase 2 caller-saved
            // allocations need no prologue save, and Phase 2b caller-saved
            // spans are saved selectively at call sites). pushq is 1-2 bytes
            // vs movq's 7-8 bytes. The Phase 2b spill slots (for selective
            // save/restore at call sites) are in the subq area, not the push
            // area, so they don't interfere.
            let n_saves = used_regs.len() as i64;
            let use_push_pop = n_saves > 0;

            if use_push_pop {
                for &reg in &used_regs {
                    let reg_name = phys_reg_name(reg);
                    self.state.emit_fmt(format_args!("    pushq %{}", reg_name));
                }
                let local_size = frame_size - n_saves * 8;
                emit_fpo_stack_alloc_x86(&mut self.state, local_size);
            } else {
                emit_fpo_stack_alloc_x86(&mut self.state, frame_size);
                for (i, &reg) in used_regs.iter().enumerate() {
                    let reg_name = phys_reg_name(reg);
                    let rsp_offset = frame_size - (i as i64 + 1) * 8;
                    self.state
                        .emit_fmt(format_args!("    movq %{}, {}(%rsp)", reg_name, rsp_offset));
                }
            }
            let actual_stack = frame_size.max(n_saves * 8);
            // Unwind info is derived from the final instruction stream after
            // the peephole (backend::cfi_synth); the prologue emits none.
            self.state.out.use_rsp_addressing = true;
            // RSP-relative addressing models a virtual frame base at the
            // caller's entry %rsp.  When the empty-local-frame elision keeps a
            // leaf function at `frame_size == 0` but the register allocator
            // still saved callee-saved homes with push/pop, the live %rsp is
            // below entry by `n_saves * 8`.  Positive references to stack
            // parameters therefore need the save area in the displacement.
            // Keeping `rsp_frame_size == 0` made the 7th+ integer parameters
            // reload saved registers instead of caller arguments
            // (gcc.c-torture/execute/20010518-1.c returned 187 instead of 91).
            self.state.out.rsp_frame_size = actual_stack;
        } else {
            // Traditional frame-pointer prologue.
            // Reset RSP-relative addressing flag: a previous FPO function may have
            // set it, and the AsmOutput is shared across all functions in the module.
            self.state.out.use_rsp_addressing = false;
            // `AsmOutput::rsp_frame_size` keeps one invariant in both modes
            // (`%rbp - %rsp == frame_size + rsp_frame_size` here, `%rsp ==
            // entry %rsp - rsp_frame_size` when the frame pointer is omitted).
            // In this mode the frame itself is not in the counter -- the
            // callee-saved pushes below are paid for out of `local_size` -- so
            // it starts at zero and tracks only what moves `%rsp` past the
            // frame: call staging and the atomic loops. A previous function's
            // value must not leak in: the shared AsmOutput outlives the
            // function, and a stale non-zero counter would put every
            // anchor-relative slot access of a >2 GiB frame off by that much.
            self.state.out.rsp_frame_size = 0;
            // CFI for this frame comes from backend::cfi_synth.
            self.state.emit("    pushq %rbp");
            self.state.emit("    movq %rsp, %rbp");
            // A frame above 2 GiB has slot offsets with no imm32 `%rbp`
            // displacement. Every access to such a slot can still be encoded
            // from `%rsp`, which the prologue leaves exactly `frame_size` below
            // `%rbp` -- but only when nothing moves `%rsp` behind the
            // allocator's back. A dynamic alloca does exactly that, so the
            // anchor is withheld there and those accesses materialise their
            // address instead.
            if frame_size > i32::MAX as i64 && !self.state.has_dyn_alloca {
                self.state.out.x86_rsp_anchor = Some(frame_size);
            }

            // Classic mcount site (-pg without -mfentry/-mnop-mcount): the
            // call belongs AFTER the frame is established — the mcount ABI
            // reads the parent PC through the frame, and GCC measures to the
            // identical shape (frame first, then `call mcount`; GCC rejects
            // -pg together with -fomit-frame-pointer). The label is recorded
            // in __mcount_loc when -mrecord-mcount is active.
            if let Some(lbl) = self.state.pending_classic_mcount_label.take() {
                if self.state.mcount.map(|m| m.record).unwrap_or(false) {
                    self.state.emit_fmt(format_args!("{}:", lbl));
                }
                self.state.emit("    call mcount");
            }

            // Save callee-saved registers with pushq
            for (idx, &reg) in used_regs.iter().enumerate() {
                let reg_name = phys_reg_name(reg);
                self.state.emit_fmt(format_args!("    pushq %{}", reg_name));
                if matches!(reg.0, 14 | 15) {
                    self.state.emit_fmt(format_args!(
                        "    # CFI_NONVOL_SAVE {} {}",
                        reg_name,
                        -16 - (idx as i64 + 1) * 8
                    ));
                }
            }

            // Allocate remaining stack space for local variables
            let local_size = frame_size - (used_regs.len() as i64 * 8);
            emit_fp_stack_alloc_x86(&mut self.state, local_size);
        }

        if func.calling_convention == crate::common::types::CallingConvention::MicrosoftX64
            && !self.no_sse
        {
            let mv = self.xmm_move(false);
            let base = ((used_regs.len() as i64 * 8 + 15) & !15) + 16;
            for n in 0..10 {
                self.state.emit_fmt(format_args!(
                    "    {mv} %xmm{}, {}(%rbp)",
                    n + 6,
                    -base - n * 16
                ));
                self.state.emit_fmt(format_args!(
                    "    # CFI_NONVOL_SAVE xmm{} {}",
                    n + 6,
                    -base - n * 16 - 16
                ));
            }
        }

        self.emit_volatile_slot_markers();

        // Publish the XMM return-register set so the late text peephole's FP
        // liveness oracle (`fp_liveness.rs`) knows exactly which of
        // `%xmm0`/`%xmm1` every `ret` of this function reads, instead of
        // inferring it from the epilogue's tail block (which a shared
        // epilogue reached by `jmp` defeats).  The marker is a GNU-as
        // comment; a function without it keeps the tail-block inference.
        let ret_xmm_mask = ret_xmm_mask(
            func.return_type,
            &func.ret_eightbyte_classes,
            func.ret_is_f128_sse,
            func.blocks.iter().any(|b| {
                b.instructions.iter().any(|inst| {
                    matches!(
                        inst,
                        Instruction::SetReturnF64Second { .. }
                            | Instruction::SetReturnF32Second { .. }
                    )
                })
            }),
        );
        // A vector return carried in `%xmm0`/`%ymm0`/`%zmm0` -- either the
        // hidden-buffer reload (`vector_ret_buffer_bytes`) or a
        // register-valued SSA vector operand of a `Return` terminator
        // (`try_lower_vector_return_simd`) -- reads bank 0 at `ret` just
        // like a scalar FP return; without this bit the FP liveness oracle
        // deletes the home-to-`%ymm0` move that produces the value.
        let vector_ret_in_xmm0 = self.vector_ret_buffer_bytes > 0
            || func.blocks.iter().any(|b| {
                matches!(&b.terminator, Terminator::Return(Some(Operand::Value(v)))
                    if self.state.vector_values.contains(&v.0))
            });
        let ret_xmm_mask = if vector_ret_in_xmm0 {
            ret_xmm_mask | 1
        } else {
            ret_xmm_mask
        };
        let ms_preserved = func.calling_convention
            == crate::common::types::CallingConvention::MicrosoftX64
            && !self.no_sse;
        let ret_xmm_mask = ret_xmm_mask | if ms_preserved { 0xffc0 } else { 0 };
        self.state
            .emit_fmt(format_args!("    # LCCC_RET_XMM {}", ret_xmm_mask));
        // How many low bits of those registers a `ret` reads: the late
        // peephole may change bits above an element only where nothing reads
        // them, and `ret` names no register in its text.
        let ret_xmm_bits = ret_xmm_bits(
            func.return_type,
            &func.ret_eightbyte_classes,
            func.ret_is_f128_sse,
            ret_xmm_mask & 2 != 0,
            vector_ret_in_xmm0,
        );
        let ret_xmm_bits = if ms_preserved {
            ret_xmm_bits.max(128)
        } else {
            ret_xmm_bits
        };
        self.state
            .emit_fmt(format_args!("    # LCCC_RET_XMM_BITS {}", ret_xmm_bits));
        // The same two facts, for the `vzeroupper` placement: a return that
        // reads `%ymm0`/`%zmm0` above bit 127 is no place for one.  A width
        // this could not bound (`RET_XMM_BITS_UNKNOWN`) reads as wide.
        self.returns_wide_register = ret_xmm_mask & 1 != 0 && ret_xmm_bits > 128;

        self.emit_gp_return_liveness_markers(func, vector_ret_in_xmm0);
        self.emit_vex_legal_marker(func);

        if func.is_variadic
            && func.calling_convention == crate::common::types::CallingConvention::MicrosoftX64
        {
            // The caller supplies these four contiguous 8-byte home slots.
            // Unnamed FP values are duplicated in the corresponding GP regs;
            // no SysV register-save area or AL-based XMM census belongs here.
            // va_start begins after ALL fixed IR parameters (including an
            // implicit sret pointer). Named slots can never be consumed by
            // this cursor; only save registers carrying unnamed arguments.
            for (slot, reg) in ["rcx", "rdx", "r8", "r9"]
                .iter()
                .enumerate()
                .skip(func.params.len().min(4))
            {
                self.state
                    .out
                    .emit_instr_reg_rbp("    movq", reg, 16 + slot as i64 * 8);
            }
        } else if func.is_variadic {
            let base = self.reg_save_area_offset;

            // Save only the GP registers that can hold VARIADIC arguments: the
            // first `num_named_int_params` registers carried named params, and
            // va_start sets gp_offset past them, so va_arg can never read their
            // save slots. (GCC/Clang skip them the same way; `sum3(a,b,c,...)`
            // saves only %rcx/%r8/%r9.) When no va_arg in the body reads the
            // INTEGER class AND the va_list never escapes (vararg_gp_save is
            // false), the whole GP block is dead and skipped — FP-only varargs
            // save nothing in the GP area (GCC's `sum_dbl` behavior).
            if self.vararg_gp_save {
                let gp_start = self.num_named_int_params.min(6);
                let gp_regs = ["rdi", "rsi", "rdx", "rcx", "r8", "r9"];
                for i in gp_start..6 {
                    self.state.with_out_checked(|o| {
                        o.emit_instr_reg_rbp("    movq", gp_regs[i], base + (i as i64) * 8)
                    });
                }
            }

            // Save only the XMM registers that can hold variadic FP arguments
            // (xmm[num_named_fp_params..7]), and only when the caller actually
            // placed any argument in an SSE register: %al holds that count
            // (0-8) for variadic calls (SysV AMD64 §3.5.7). When no va_arg in
            // the body reads the SSE class AND the va_list never escapes
            // (vararg_fp_save is false), the whole XMM block is skipped —
            // integer-only varargs (printf/printk wrappers) save nothing here,
            // not even behind the %al gate.
            if !self.no_sse && self.vararg_fp_save {
                let fp_start = self.num_named_fp_params.min(8);
                if fp_start < 8 {
                    let skip = self.state.fresh_label("no_fp_save");
                    self.state.emit("    testb %al, %al");
                    self.state.out.emit_jcc_label("    je", &skip);
                    let mv_ins = if self.isa.simd {
                        "    movdqu"
                    } else {
                        "    movups"
                    };
                    for i in fp_start..8usize {
                        // rsp-aware emitter: emits `offset(%rbp)` in rbp mode
                        // and `(frame_size + offset)(%rsp)` in FPO mode.
                        let xmm = format!("xmm{}", i);
                        self.state.with_out_checked(|o| {
                            o.emit_instr_reg_rbp(mv_ins, &xmm, base + 48 + (i as i64) * 16)
                        });
                    }
                    self.state.out.emit_named_label(&skip);
                }
            }
        }
        self.emit_apply_args_capture();
        self.populate_alignment_and_zero_remat(func);
    }

    fn populate_alignment_and_zero_remat(&mut self, func: &IrFunction) {
        if !func.is_naked && !crate::common::types::target_is_32bit() && !self.state.has_dyn_alloca
        {
            let param_allocas: FxHashSet<u32> =
                func.param_alloca_values.iter().map(|v| v.0).collect();
            let mut aligned16_allocas = FxHashSet::default();
            for block in &func.blocks {
                for inst in &block.instructions {
                    if let Instruction::Alloca { dest, .. } = inst {
                        if param_allocas.contains(&dest.0) {
                            continue;
                        }
                        let is_aligned = match self.state.resolve_slot_addr(dest.0) {
                            Some(crate::backend::state::SlotAddr::Direct(slot)) => {
                                slot.0 < 0
                                    && if self.state.out.use_rsp_addressing {
                                        self.state.out.rsp_frame_size > 0
                                            && slot.0.rem_euclid(16) == 8
                                    } else {
                                        slot.0.rem_euclid(16) == 0
                                    }
                            }
                            Some(crate::backend::state::SlotAddr::OverAligned(_, align)) => {
                                align >= 16 && align.is_power_of_two()
                            }
                            _ => false,
                        };
                        if is_aligned {
                            aligned16_allocas.insert(dest.0);
                        }
                    }
                }
            }
            let (a16, m16) = crate::backend::global_alignment::compute_ptr_alignment_16(
                func,
                &aligned16_allocas,
                &self.state.aligned16_globals,
                self.state.aligned16_static_params.get(&func.name),
            );
            self.aligned16_values = a16;
            self.mod16_values = m16;
        }
        if !func.is_naked {
            self.remat_zero_allocas =
                collect_remat_zero_allocas(func, &self.state.volatile_alloca_values);
        }
    }

    /// Preserve source-level volatile semantics through the late text
    /// peephole.
    ///
    /// One `# LCCC_VOLATILE_SLOT` GNU-as comment per source-level volatile
    /// local, naming the final direct slot address. The marker is consumed
    /// only by LCCC's peephole pre-scan, which would otherwise treat a
    /// volatile local as an ordinary dead stack temporary after the
    /// register/FP shuttle rewrites.
    fn emit_volatile_slot_markers(&mut self) {
        let mut volatile_ids: Vec<u32> =
            self.state.volatile_alloca_values.iter().copied().collect();
        volatile_ids.sort_unstable();
        for id in volatile_ids {
            if let Some(slot) = self.state.get_slot(id) {
                // The marker must name the slot exactly as the access
                // instructions spell it, so it goes through the same operand
                // splitter: `%rbp` normally, the `%rsp` anchor for a frame past
                // imm32, `%rsp` directly when the frame pointer is omitted.
                // A slot no anchor can name is reached through `(%rcx)`, which
                // the peephole cannot mistake for a direct slot, so it needs
                // no marker.
                if let Some((disp, base)) = self.state.out.slot_operand_parts_opt(slot.0) {
                    self.state.emit_fmt(format_args!(
                        "    # LCCC_VOLATILE_SLOT {}{}",
                        disp,
                        base.spelling()
                    ));
                }
            }
        }
    }

    /// Fill the `__builtin_apply_args` block with the incoming argument
    /// registers, before anything in the function can have written one.
    ///
    /// The builtin used to read the registers where it stood in the body.
    /// By then `%al` held the size of the block it was about to allocate, the
    /// prologue's parallel copy might have moved parameters between argument
    /// registers, any earlier statement might have overwritten the rest, and
    /// the save itself staged its pointer in `%r10`, an allocatable home
    /// (`f(a, .., h) { p = __builtin_apply_args(); return a + .. + h; }`
    /// returned garbage at -O1 and above).  GCC captures at entry for the
    /// same reason.
    ///
    /// Every register that can carry an argument is saved, under either
    /// calling convention.  The vector registers are saved whatever `%al`
    /// says: only a caller of a variadic or unprototyped function sets it.
    fn emit_apply_args_capture(&mut self) {
        let Some(base) = self.apply_args_capture_offset else {
            return;
        };
        for (i, reg) in super::intrinsics::APPLY_ARGS_GPRS.iter().enumerate() {
            self.state
                .out
                .emit_instr_reg_rbp("    movq", reg, base + 8 * i as i64);
        }
        self.state.with_out_checked(|o| {
            o.emit_instr_reg_rbp(
                "    movq",
                "rax",
                base + super::intrinsics::APPLY_ARGS_AL_OFFSET,
            )
        });
        if !self.no_sse {
            let mv_ins = if self.isa.simd {
                "    movdqu"
            } else {
                "    movups"
            };
            for i in 0..super::intrinsics::APPLY_ARGS_XMMS {
                let xmm = format!("xmm{i}");
                self.state.with_out_checked(|o| {
                    o.emit_instr_reg_rbp(
                        mv_ins,
                        &xmm,
                        base + super::intrinsics::APPLY_ARGS_XMM_OFFSET + 16 * i,
                    )
                });
            }
        }
    }

    pub(super) fn emit_epilogue_impl(&mut self, frame_size: i64) {
        self.state.flush_epilogue_loc();
        let used_regs = self.used_callee_saved.clone();
        let num_saved = used_regs.len() as i64;
        let omit_fp = self.state.omit_frame_pointer;
        let ms_abi = self.state.func_calling_convention
            == crate::common::types::CallingConvention::MicrosoftX64;
        if ms_abi && !self.no_sse {
            let mv = self.xmm_move(false);
            let base = ((num_saved * 8 + 15) & !15) + 16;
            for n in 0..10 {
                self.state.emit_fmt(format_args!(
                    "    {mv} {}(%rbp), %xmm{}",
                    -base - n * 16,
                    n + 6
                ));
            }
        }

        if omit_fp {
            let use_push_pop = num_saved > 0;

            if use_push_pop {
                let local_size = frame_size - num_saved * 8;
                if local_size > 0 {
                    emit_stack_adjust_x86(&mut self.state, StackAdjust::Release, local_size);
                }
                for &reg in used_regs.iter().rev() {
                    let reg_name = phys_reg_name(reg);
                    self.state.emit_fmt(format_args!("    popq %{}", reg_name));
                }
            } else {
                for (i, &reg) in used_regs.iter().enumerate() {
                    let reg_name = phys_reg_name(reg);
                    let offset = frame_size - (i as i64 + 1) * 8;
                    self.state
                        .emit_fmt(format_args!("    movq {}(%rsp), %{}", offset, reg_name));
                }
                if frame_size > 0 {
                    emit_stack_adjust_x86(&mut self.state, StackAdjust::Release, frame_size);
                }
            }
        } else {
            // Traditional epilogue: restore from pushes, then popq %rbp
            if num_saved > 0 {
                self.state
                    .emit_fmt(format_args!("    leaq {}(%rbp), %rsp", -(num_saved * 8)));
            } else {
                self.state.emit("    movq %rbp, %rsp");
            }
            for &reg in used_regs.iter().rev() {
                let reg_name = phys_reg_name(reg);
                self.state.emit_fmt(format_args!("    popq %{}", reg_name));
            }
            self.state.emit("    popq %rbp");
        }
        let _ = frame_size;
    }

    /// Capture-store a 64-bit GPR into the parameter home slot.
    // Copy exactly the bytes of an indirect Microsoft record parameter.
    // RAX is the source, R11 may hold an aligned destination, and no incoming
    // argument register may be clobbered. Preserve R10's static-chain role.
    fn emit_capture_byref_record(&mut self, dst: CaptureDst, size: usize) {
        self.state.emit("    pushq %r10");
        let mut offset = 0;
        for (width, op, reg) in [
            (8, "movq", "r10"),
            (4, "movl", "r10d"),
            (2, "movw", "r10w"),
            (1, "movb", "r10b"),
        ] {
            while size - offset >= width {
                self.state
                    .emit_fmt(format_args!("    {} {}(%rax), %{}", op, offset, reg));
                match dst {
                    CaptureDst::Raw(base) => self.state.emit_fmt(format_args!(
                        "    {} %{}, {}(%rbp)",
                        op,
                        reg,
                        base + offset as i64
                    )),
                    CaptureDst::Aligned => self
                        .state
                        .emit_fmt(format_args!("    {} %{}, {}(%r11)", op, reg, offset)),
                }
                offset += width;
            }
        }
        self.state.emit("    popq %r10");
    }

    fn emit_capture_store_qword(&mut self, dst: CaptureDst, src_reg: &str, off: i64) {
        match dst {
            CaptureDst::Raw(b) => {
                self.state
                    .out
                    .emit_instr_reg_rbp("    movq", src_reg, b + off);
            }
            CaptureDst::Aligned => self
                .state
                .emit_fmt(format_args!("    movq %{}, {}(%r11)", src_reg, off)),
        }
    }

    /// Capture-store a 64-bit XMM payload into the parameter home slot.
    /// MOVQ xmm->m64 is SSE2; under `-mno-sse2 -msse` (an x86-64 `__m64` or
    /// other 8-byte vector parameter arrives in an XMM register) MOVLPS
    /// stores the same eight bytes with SSE1, as GCC does.
    fn emit_capture_store_xmm(&mut self, dst: CaptureDst, src_reg: &str, off: i64) {
        let mov = if self.isa.simd {
            "    movq"
        } else {
            "    movlps"
        };
        match dst {
            CaptureDst::Raw(b) => {
                self.state
                    .with_out_checked(|o| o.emit_instr_reg_rbp(mov, src_reg, b + off));
            }
            CaptureDst::Aligned => self
                .state
                .emit_fmt(format_args!("{} %{}, {}(%r11)", mov, src_reg, off)),
        }
    }

    /// Capture-store one whole vector argument register (F128SseReg):
    /// `movdqu %xmmN` for 16 bytes, `vmovdqu %ymmN` / `vmovdqu64 %zmmN` for
    /// the 32 / 64-byte AVX aggregate shapes.
    fn emit_capture_store_vector(&mut self, dst: CaptureDst, size: usize, reg_idx: usize) {
        let (mov, reg) = super::calls::vector_reg_move(size, reg_idx);
        match dst {
            CaptureDst::Raw(b) => {
                self.state
                    .out
                    .emit_instr_reg_rbp(&format!("    {mov}"), &reg, b);
            }
            CaptureDst::Aligned => self
                .state
                .emit_fmt(format_args!("    {mov} %{reg}, (%r11)")),
        }
    }

    /// `leaq` the private buffer of a `%ymm0`/`%zmm0`-returned aggregate
    /// (`vector_ret_buffer_offset`, frame-relative) into `reg`.
    pub(super) fn emit_vector_ret_buffer_addr(&mut self, reg: &str) {
        // The buffer lies below the frame base, so its offset is negative;
        // zero is "not reserved" (`hidden_return_pointer_is_read` saw no
        // reader).  Handing out the frame base as the buffer would let the
        // callee write over its own return address, so this is checked in
        // every build.
        assert!(
            self.vector_ret_buffer_bytes > 0 && self.vector_ret_buffer_offset < 0,
            "the hidden return buffer is addressed but was not reserved"
        );
        self.state
            .out
            .emit_instr_rbp_reg("    leaq", self.vector_ret_buffer_offset, reg);
    }

    /// Capture-store the x87 ST0 80-bit image (F128AlwaysStack).
    fn emit_capture_fstpt(&mut self, dst: CaptureDst, off: i64) {
        match dst {
            CaptureDst::Raw(b) => {
                self.state
                    .with_out_checked(|o| o.emit_instr_rbp("    fstpt", b + off));
            }
            CaptureDst::Aligned => self.state.emit_fmt(format_args!("    fstpt {}(%r11)", off)),
        }
    }

    /// The parameter classes of `func` under this emitter's ABI
    /// configuration.
    ///
    /// One construction for every consumer: `emit_store_params_impl` installs
    /// the result as `state.param_classes`, and the frame scan in
    /// `calculate_stack_space_impl` -- which runs BEFORE that, while
    /// `state.param_classes` still describes the previously emitted function
    /// -- classifies `func` itself through this same call.
    pub(super) fn classify_params_of(&self, func: &IrFunction) -> Vec<ParamClass> {
        let mut config = self.call_abi_config_impl();
        config.microsoft_x64 =
            func.calling_convention == crate::common::types::CallingConvention::MicrosoftX64;
        classify_params(func, &config)
    }

    pub(super) fn emit_store_params_impl(&mut self, func: &IrFunction) {
        // One O(instructions + params) pass replaces every
        // parameter-home full scan in this prologue.
        let param_homes = ParamAllocaIndex::build(func);
        let xmm_regs = [
            "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7",
        ];
        let param_classes = self.classify_params_of(func);
        // What the `vzeroupper` placement cannot read off the text
        // (`x86_vzeroupper`).  A 256- or 512-bit argument arrives in a
        // `%ymm`/`%zmm` register: the upper halves are in use from the first
        // instruction on, whether or not this function ever touches the
        // argument at that width (a dead parameter, one read lane by lane
        // from its home) -- GCC's AVX_U128 entry mode, Clang's YMM live-in;
        // without it `void f(__m256 a) { g(); }` ran a legacy-SSE `g` with
        // every XMM write merging into the stale upper half.  And a return
        // that hands back a wide register must keep it.  A function without
        // this line is not touched.
        if self.places_vzeroupper() {
            let wide_in = param_classes
                .iter()
                .any(|class| matches!(class, ParamClass::F128SseReg { size, .. } if *size > 16));
            self.state
                .emit(&crate::backend::x86_vzeroupper::function_marker(
                    wide_in,
                    self.returns_wide_register,
                ));
        }
        self.state.param_classes = param_classes.clone();
        self.state.num_params = func.params.len();
        self.state.func_is_variadic = func.is_variadic;

        self.state.param_alloca_slots = (0..func.params.len())
            .map(|i| {
                param_homes.get(i).and_then(|(dest, ty)| {
                    self.state.get_slot(dest.0).map(|slot| (slot, ty, dest.0))
                })
            })
            .collect();

        // Build a map of param_idx -> ParamRef dest Value for fast lookup.
        // This is used to optimize parameter storage: when the ParamRef dest
        // is register-allocated, we can store the ABI arg register directly
        // to the callee-saved register, skipping the alloca slot entirely.
        let mut paramref_dests: Vec<Option<Value>> = vec![None; func.params.len()];
        // ParamRef result type per parameter (may be narrower than the
        // declared parameter type); drives the typed early materialisation
        // of late ABI reads below.
        let mut paramref_tys: Vec<Option<IrType>> = vec![None; func.params.len()];
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::ParamRef {
                    dest,
                    param_idx,
                    ty,
                } = inst
                {
                    if *param_idx < paramref_dests.len() {
                        paramref_dests[*param_idx] = Some(*dest);
                        paramref_tys[*param_idx] = Some(*ty);
                    }
                }
            }
        }

        // In RBP mode: stack args start at 16(%rbp) = return_addr(8) + saved_rbp(8).
        // In FPO mode: no saved rbp, so stack args start at 8 from the virtual rbp
        // (which is entry_rsp = return_addr).
        let stack_base: i64 = if self.state.omit_frame_pointer { 8 } else { 16 };

        // Build a map from physical register -> list of param indices that use it,
        // so we can detect when two params share the same callee-saved register.
        let mut reg_to_params: crate::common::fx_hash::FxHashMap<u8, Vec<usize>> =
            crate::common::fx_hash::FxHashMap::default();
        for (i, _) in func.params.iter().enumerate() {
            if let Some(paramref_dest) = paramref_dests[i] {
                if let Some(&phys_reg) = self.reg_assignments.get(&paramref_dest.0) {
                    reg_to_params.entry(phys_reg.0).or_default().push(i);
                }
            }
        }

        // Deferred FP pre-stores: (param_idx, abi_xmm_idx, home_phys, dest_name, is_f32).
        // They are emitted AFTER the main loop in an order where a home register
        // never clobbers an un-consumed ABI argument register — a home may be
        // xmm2..xmm7, which double as ABI arg registers for other params, and
        // pre-storing in param order then destroys a later param's incoming
        // value (observed miscompile: constp(a, b, scale) computed (a+b)*a
        // because a's home xmm2 clobbered scale's ABI xmm2).
        let mut fp_prestores: Vec<(usize, usize, PhysReg, &'static str, FpPrestoreKind)> =
            Vec::new();
        // Vector parameters (`F128SseReg` 16/32 bytes) read through one
        // entry-prefix VecLoad with an XMM home: the incoming register moves
        // straight into the home (same ordered parallel copy as the scalar
        // FP pre-stores), the alloca slot is dead and the load emits nothing.
        let vector_direct = crate::backend::stack_layout::x86_vector_param_loads(func);
        // Deferred integer/pointer pre-stores form a parallel-copy problem:
        // caller-saved homes such as r8/r9/rdi/rsi can still contain a later
        // incoming argument.  Emit them after collection in a dependency-safe
        // order and break cycles through reserved scratch %rax.
        // (param_idx, current source, original ABI source, destination, home)
        let mut gpr_prestores: Vec<(usize, &'static str, &'static str, &'static str, PhysReg)> =
            Vec::new();

        for (i, _param) in func.params.iter().enumerate() {
            let class = param_classes[i];
            if self
                .state
                .param_alloca_slots
                .get(i)
                .copied()
                .flatten()
                .is_some_and(|(_, _, id)| self.state.incoming_byval_slots.contains_key(&id))
            {
                // Storage is already initialized by the caller's by-value
                // copy. Do not read/store it again in the capture prologue.
                continue;
            }

            if let ParamClass::RegReturnBuffer { .. } = class {
                // The hidden return pointer of a `%ymm0`/`%zmm0`-returned
                // aggregate: no incoming register, its value is the address
                // of the private frame buffer. Home it in the parameter's
                // alloca slot when one exists; a slot-less parameter is read
                // through `emit_param_ref_impl`, which materialises the same
                // address on demand.
                if let Some((slot, _, _)) = self.state.param_alloca_slots[i] {
                    self.emit_vector_ret_buffer_addr("rax");
                    self.state
                        .with_out_checked(|o| o.emit_instr_reg_rbp("    movq", "rax", slot.0));
                }
                continue;
            }

            if let ParamClass::F128SseReg { reg_idx, size: 64 } = class {
                if let Some(param_alloca) = func.param_alloca_values.get(i) {
                    if let Some(home) = self.zmm_home(param_alloca.0) {
                        // Incoming `%zmm0`..`%zmm7` and homed `%zmm16`..`%zmm31`
                        // are disjoint banks, so direct capture never clobbers
                        // another parameter register.
                        self.state
                            .emit_fmt(format_args!("    vmovdqa64 %zmm{reg_idx}, %{home}"));
                        continue;
                    }
                }
            }

            if let (ParamClass::F128SseReg { reg_idx, size }, Some(Some((load_dest, bytes)))) =
                (class, vector_direct.get(i))
            {
                if size == *bytes && matches!(size, 16 | 32) {
                    if let Some(&phys_reg) = self.reg_assignments.get(&load_dest.0) {
                        if super::emit::is_xmm_reg(phys_reg) {
                            fp_prestores.push((
                                i,
                                reg_idx,
                                phys_reg,
                                phys_reg_name(phys_reg),
                                if size == 32 {
                                    FpPrestoreKind::V256
                                } else {
                                    FpPrestoreKind::V128
                                },
                            ));
                            self.state.vec_param_preloaded.insert(load_dest.0);
                            continue;
                        }
                    }
                }
            }

            // Pre-store optimization: when a param's alloca is dead (eliminated by
            // dead param alloca analysis) but the ParamRef dest is register-assigned,
            // store the ABI arg register directly to the assigned physical register
            // in the prologue. This is critical because:
            // 1. Dead alloca means no stack slot exists for this param
            // 2. The ABI register (rdi, rsi, etc.) is caller-saved and will be clobbered
            // 3. We must save the value NOW, before any other code runs
            // 4. emit_param_ref will see param_pre_stored and skip code generation
            if let Some(paramref_dest) = paramref_dests[i] {
                let has_slot = param_homes
                    .get(i)
                    .and_then(|(dest, _)| self.state.get_slot(dest.0))
                    .is_some();
                if self.state.ra_config.debug_param_store {
                    let reg = self.reg_assignments.get(&paramref_dest.0);
                    lccc::cli::stderr_line(format_args!(
                        "[PRE-STORE] param {} paramref_dest={} has_slot={} reg={:?}",
                        i, paramref_dest.0, has_slot, reg
                    ));
                }
                if !has_slot {
                    if let Some(&phys_reg) = self.reg_assignments.get(&paramref_dest.0) {
                        // Callee-saved GPRs can be copied immediately.  x86-64
                        // caller-saved GPR homes (PhysReg 10..16) are legal for
                        // values proven not to span a call, but their moves are
                        // deferred below because a destination may still hold a
                        // different incoming ABI argument. XMM homes use their
                        // own ordered parallel-copy set for the same reason.
                        // The GPR pool is X86_CALLEE_SAVED_WITH_RBP (1..=6)
                        // whenever the frame pointer is omitted; rbp(6) is a
                        // legal callee-saved home then. The old 1..=5 range
                        // left rbp-homed params unclassified, so no pre-store
                        // was emitted and the ParamRef fell back to an ABI
                        // read that copy-propagation could corrupt
                        // (sqlite_vdbe_peephole: `op` read from %dil).
                        let is_callee_saved = phys_reg.0 >= 1 && phys_reg.0 <= 6;
                        let is_caller_saved_gpr =
                            (10..=16).contains(&phys_reg.0) || (40..=55).contains(&phys_reg.0);
                        let is_xmm = super::emit::is_xmm_reg(phys_reg);
                        if self.state.ra_config.debug_param_store {
                            let shared =
                                reg_to_params.get(&phys_reg.0).is_some_and(|u| u.len() > 1);
                            lccc::cli::stderr_line(format_args!(
                                "[PRE-STORE]   callee={} caller={} shared={} class={:?}",
                                is_callee_saved, is_caller_saved_gpr, shared, class
                            ));
                        }
                        if is_callee_saved || is_caller_saved_gpr || is_xmm {
                            let shared = reg_to_params
                                .get(&phys_reg.0)
                                .is_some_and(|users| users.len() > 1);
                            if !shared {
                                let dest_reg = phys_reg_name(phys_reg);
                                if let ParamClass::IntReg { reg_idx } = class {
                                    let source = X86_ARG_REGS[reg_idx];
                                    if is_caller_saved_gpr {
                                        gpr_prestores.push((i, source, source, dest_reg, phys_reg));
                                    } else {
                                        self.state
                                            .out
                                            .emit_instr_reg_reg("    movq", source, dest_reg);
                                        self.state.param_pre_stored.insert(i);
                                        self.param_source_regs.insert(phys_reg.0, source);
                                    }
                                } else if let ParamClass::FloatReg { reg_idx } = class {
                                    if is_xmm {
                                        // FP pre-store: DEFERRED (see above).
                                        // Record the ABI register and home so the
                                        // deferred pass can order them safely.
                                        fp_prestores.push((
                                            i,
                                            reg_idx,
                                            phys_reg,
                                            dest_reg,
                                            if func.params[i].ty == IrType::F32 {
                                                FpPrestoreKind::F32
                                            } else {
                                                FpPrestoreKind::F64
                                            },
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
            } else {
                // DEBUG: dump entry block instructions for this param
                if self.state.ra_config.debug_param_store {
                    if let Some((alloca_dest, _)) = param_homes.get(i) {
                        lccc::cli::stderr_line(format_args!(
                            "[PARAM-STORE] param {} has alloca dest={}, no ParamRef",
                            i, alloca_dest.0
                        ));
                        lccc::cli::stderr_line(format_args!(
                            "[PARAM-STORE] has_slot={}",
                            self.state.get_slot(alloca_dest.0).is_some()
                        ));
                        for (bi, block) in func.blocks.iter().enumerate() {
                            for inst in &block.instructions {
                                match inst {
                                    Instruction::Store { ptr, val, .. }
                                        if ptr.0 == alloca_dest.0 =>
                                    {
                                        lccc::cli::stderr_line(format_args!(
                                            "[PARAM-STORE]   block[{}] Store to alloca: val={:?}",
                                            bi, val
                                        ))
                                    }
                                    Instruction::Load { ptr, dest, .. }
                                        if ptr.0 == alloca_dest.0 =>
                                    {
                                        lccc::cli::stderr_line(format_args!(
                                            "[PARAM-STORE]   block[{}] Load from alloca: dest={}",
                                            bi, dest.0
                                        ))
                                    }
                                    Instruction::Copy { dest, src } => {
                                        lccc::cli::stderr_line(format_args!(
                                            "[PARAM-STORE]   block[{}] Copy dest={} src={:?}",
                                            bi, dest.0, src
                                        ))
                                    }
                                    Instruction::ParamRef {
                                        dest, param_idx, ..
                                    } => lccc::cli::stderr_line(format_args!(
                                        "[PARAM-STORE]   block[{}] ParamRef dest={} idx={}",
                                        bi, dest.0, param_idx
                                    )),
                                    _ => {}
                                }
                            }
                        }
                        for (&vid, &reg) in self.reg_assignments.iter() {
                            lccc::cli::stderr_line(format_args!(
                                "[PARAM-STORE]   reg_assign: val={} -> PhysReg({})",
                                vid, reg.0
                            ));
                        }
                    }
                }
                // No ParamRef for this param. The alloca may have been promoted
                // by mem2reg, converting Store/Load chains to direct SSA references.
                // After promotion, the param value flows through Copy/Cast chains.
                //
                // The register allocator may have assigned a promoted value to a
                // callee-saved register. We must copy the ABI arg register to it
                // in the prologue, because ABI registers get clobbered by calls.
                //
                // Strategy: find the alloca for this param, then search for Store
                // instructions that write TO that alloca. The Store's source value
                // (which may be a Copy from the original param) tells us which SSA
                // value represents the parameter after store-to-load forwarding.
                let has_slot = param_homes
                    .get(i)
                    .and_then(|(dest, _)| self.state.get_slot(dest.0))
                    .is_some();
                if !has_slot {
                    if let Some((alloca_dest, _)) = param_homes.get(i) {
                        let alloca_id = alloca_dest.0;
                        // Collect all SSA values stored to this alloca, then
                        // propagate through Copy chains to find all derived values.
                        // Any of these that are register-assigned need the ABI arg
                        // saved in the prologue.
                        let mut param_vals: Vec<u32> = Vec::new();
                        for block in &func.blocks {
                            for inst in &block.instructions {
                                if let Instruction::Store { ptr, val, .. } = inst {
                                    if ptr.0 == alloca_id {
                                        if let crate::ir::instruction::Operand::Value(v) = val {
                                            param_vals.push(v.0);
                                        }
                                    }
                                }
                            }
                        }
                        // Propagate through Copy chains
                        let mut all_vals: crate::common::fx_hash::FxHashSet<u32> =
                            param_vals.iter().copied().collect();
                        let mut changed_prop = true;
                        while changed_prop {
                            changed_prop = false;
                            for block in &func.blocks {
                                for inst in &block.instructions {
                                    if let Instruction::Copy {
                                        dest,
                                        src: crate::ir::instruction::Operand::Value(v),
                                    } = inst
                                    {
                                        if all_vals.contains(&v.0) && all_vals.insert(dest.0) {
                                            changed_prop = true;
                                        }
                                    }
                                }
                            }
                        }
                        // Check if any derived value is callee-saved register-assigned
                        for &vid in &all_vals {
                            if let Some(&phys_reg) = self.reg_assignments.get(&vid) {
                                let is_callee_saved = phys_reg.0 >= 1 && phys_reg.0 <= 5;
                                if is_callee_saved {
                                    let dest_reg = phys_reg_name(phys_reg);
                                    if let ParamClass::IntReg { reg_idx } = class {
                                        self.state.with_out_checked(|o| {
                                            o.emit_instr_reg_reg(
                                                "    movq",
                                                X86_ARG_REGS[reg_idx],
                                                dest_reg,
                                            )
                                        });
                                        self.state.param_pre_stored.insert(i);
                                        self.param_source_regs
                                            .insert(phys_reg.0, X86_ARG_REGS[reg_idx]);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
            }

            let (slot, ty, dest_id) = if let Some((dest, ty)) = param_homes.get(i) {
                if let Some(slot) = self.state.get_slot(dest.0) {
                    (slot, ty, dest.0)
                } else {
                    continue;
                }
            } else {
                continue;
            };

            // Over-aligned (>16) parameter allocas: the slot is padded by
            // (align-1) and every access resolves the EFFECTIVE aligned
            // address — the capture must target it too, or the aligned
            // reads desync from the written data (the same class the
            // StructStack arm fixed for _Alignas(32) structs; extended
            // here to every capture class, including the capture-only
            // ones — F128/I128/struct-by-reg — that no IR-level store
            // re-homes afterwards).
            //
            // %r11 is the aligned-base scratch: it has no SysV incoming
            // role (rdi,rsi,rdx,rcx,r8,r9 are the argument registers and
            // %r10 carries the nested-function static chain), so it is
            // dead by construction here and the parallel-copy pass
            // reserves only %rax.
            let over_align = self.state.alloca_over_align(dest_id).filter(|&a| a > 16);
            if let Some(a) = over_align {
                self.state
                    .with_out_checked(|o| o.emit_instr_rbp_reg("    leaq", slot.0, "r11"));
                self.state
                    .out
                    .emit_instr_imm_reg("    addq", (a - 1) as i64, "r11");
                self.state
                    .out
                    .emit_instr_imm_reg("    andq", -(a as i64), "r11");
            }
            let dst = if over_align.is_some() {
                CaptureDst::Aligned
            } else {
                CaptureDst::Raw(slot.0)
            };

            match class {
                // I64RegPair exists only under i686 gcc_regparm_mode; this
                // backend never sets that config flag.
                ParamClass::I64RegPair { .. } => unreachable!("I64RegPair is i686-regparm-only"),
                ParamClass::IntReg { reg_idx } => {
                    // Always store the full 64-bit register to ensure the entire 8-byte
                    // slot is initialized. Using a typed store (e.g., movl for I32) would
                    // only write 4 bytes, leaving the upper bytes uninitialized. Later
                    // untyped loads via value_to_reg use movq (8 bytes), which would read
                    // uninitialized memory and trigger valgrind errors.
                    // The typed load in emit_param_ref_impl correctly extracts only the
                    // meaningful bytes (e.g., movslq for I32).
                    self.emit_capture_store_qword(dst, X86_ARG_REGS[reg_idx], 0);
                }
                ParamClass::FloatReg { reg_idx } => {
                    if ty == IrType::U16 {
                        self.emit_scalar_xmm_to_gpr(xmm_regs[reg_idx], "rax", Some("eax"));
                        self.state.emit("    movzwl %ax, %eax");
                        self.emit_capture_store_qword(dst, "rax", 0);
                    } else if (ty == IrType::F32 || ty == IrType::D32) && !self.isa.simd {
                        // SSE1 has no XMM->GPR MOVD. Capture the low word
                        // directly, preserving the existing zero-extended
                        // eight-byte home contract without touching another
                        // incoming FP argument register.
                        let (low, high) = match dst {
                            CaptureDst::Raw(b) => (self.slot_ref(b), self.slot_ref(b + 4)),
                            CaptureDst::Aligned => ("(%r11)".into(), "4(%r11)".into()),
                        };
                        self.state
                            .emit_fmt(format_args!("    movss %{}, {}", xmm_regs[reg_idx], low));
                        self.state.emit_fmt(format_args!("    movl $0, {}", high));
                    } else if ty == IrType::F32 || ty == IrType::D32 {
                        self.state
                            .out
                            .emit_instr_reg_reg("    movd", xmm_regs[reg_idx], "eax");
                        self.emit_capture_store_qword(dst, "rax", 0);
                    } else {
                        self.emit_capture_store_xmm(dst, xmm_regs[reg_idx], 0);
                    }
                }
                ParamClass::I128RegPair { base_reg_idx } => {
                    self.emit_capture_store_qword(dst, X86_ARG_REGS[base_reg_idx], 0);
                    self.emit_capture_store_qword(dst, X86_ARG_REGS[base_reg_idx + 1], 8);
                }
                ParamClass::StructByValReg { base_reg_idx, size } => {
                    self.emit_capture_store_qword(dst, X86_ARG_REGS[base_reg_idx], 0);
                    if size > 8 {
                        self.emit_capture_store_qword(dst, X86_ARG_REGS[base_reg_idx + 1], 8);
                    }
                }
                ParamClass::StructSseReg {
                    lo_fp_idx,
                    hi_fp_idx,
                    ..
                } => {
                    self.emit_capture_store_xmm(dst, xmm_regs[lo_fp_idx], 0);
                    if let Some(hi) = hi_fp_idx {
                        self.emit_capture_store_xmm(dst, xmm_regs[hi], 8);
                    }
                }
                ParamClass::F128SseReg { reg_idx, size } => {
                    // The whole object arrives in ONE vector register: 16
                    // bytes (`_Float128`, `[SSE, SSEUP]`) in an `%xmm`, the
                    // AVX shapes in a `%ymm` / `%zmm`.
                    self.emit_capture_store_vector(dst, size, reg_idx);
                }
                ParamClass::StructMixedIntSseReg {
                    int_reg_idx,
                    fp_reg_idx,
                    ..
                } => {
                    self.emit_capture_store_qword(dst, X86_ARG_REGS[int_reg_idx], 0);
                    self.emit_capture_store_xmm(dst, xmm_regs[fp_reg_idx], 8);
                }
                ParamClass::StructMixedSseIntReg {
                    fp_reg_idx,
                    int_reg_idx,
                    ..
                } => {
                    self.emit_capture_store_xmm(dst, xmm_regs[fp_reg_idx], 0);
                    self.emit_capture_store_qword(dst, X86_ARG_REGS[int_reg_idx], 8);
                }
                ParamClass::F128AlwaysStack { offset } => {
                    let src = stack_base + offset;
                    self.state.with_out_checked(|o| o.emit_instr_rbp("    fldt", src));
                    self.emit_capture_fstpt(dst, 0);
                }
                ParamClass::I128Stack { offset } => {
                    let src = stack_base + offset;
                    self.state.with_out_checked(|o| o.emit_instr_rbp_reg("    movq", src, "rax"));
                    self.emit_capture_store_qword(dst, "rax", 0);
                    self.state
                        .out
                        .emit_instr_rbp_reg("    movq", src + 8, "rax");
                    self.emit_capture_store_qword(dst, "rax", 8);
                }
                ParamClass::StackScalar { offset } => {
                    // Load from caller's stack frame and store full 8 bytes to ensure
                    // the entire slot is initialized (see IntReg comment above).
                    let src = stack_base + offset;
                    self.state.with_out_checked(|o| o.emit_instr_rbp_reg("    movq", src, "rax"));
                    self.emit_capture_store_qword(dst, "rax", 0);
                }
                ParamClass::StructStack { offset, size }
                | ParamClass::LargeStructStack { offset, size } => {
                    let src = stack_base + offset;
                    let n_qwords = size.div_ceil(8);
                    // Over-aligned (>16) parameter allocas have their slot
                    // oversized by (align-1); the EFFECTIVE address is
                    // align_up(slot, align). `&s` (via value_to_reg) resolves
                    // that same aligned address, so the copy must target it
                    // too — writing the raw slot desyncs the two by the
                    // alignment pad (the _Alignas(32) struct param
                    // regression). The aligned base is pre-computed in %r11
                    // above (a register with no SysV incoming role — see the
                    // comment there; %rcx is NOT usable here: it may still
                    // carry an uncaptured third integer argument).
                    for qi in 0..n_qwords {
                        let src_off = src + (qi as i64 * 8);
                        self.state
                            .out
                            .emit_instr_rbp_reg("    movq", src_off, "rax");
                        self.emit_capture_store_qword(dst, "rax", qi as i64 * 8);
                    }
                }
                ParamClass::LargeStructByRefReg { reg_idx, size } => {
                    self.state
                        .emit_fmt(format_args!("    movq %{}, %rax", X86_ARG_REGS[reg_idx]));
                    self.emit_capture_byref_record(dst, size);
                }
                ParamClass::LargeStructByRefStack { offset, size } => {
                    self.state
                        .out
                        .emit_instr_rbp_reg("    movq", stack_base + offset, "rax");
                    self.emit_capture_byref_record(dst, size);
                }
                ParamClass::F128FpReg { .. }
                | ParamClass::F128GpPair { .. }
                | ParamClass::F128Stack { .. }
                | ParamClass::StructSplitRegStack { .. }
                // AAPCS64-only (`homogeneous_fp_aggregates`).
                | ParamClass::StructHfaReg { .. }
                | ParamClass::ZeroSizeSkip => {}
                // Homed at the top of the loop (no incoming register).
                ParamClass::RegReturnBuffer { .. } => {}
            }
        }

        // LATE ABI READS. A register parameter whose ParamRef is neither
        // pre-stored nor backed by an alloca slot is read from its incoming
        // ABI register AT THE PARAMREF SITE in the body (`emit_param_ref_impl`
        // fallback / `try_lower_paramref_typed` case 2). That register is
        // guaranteed intact only at function entry: the parallel copies below
        // may move ANOTHER parameter into it (at1/at2/at3: the atomic pointer
        // param was left unhomed by `remove_ineligible_operands`, param 3 took
        // %rdi as its caller-saved home, and the prologue emitted
        // `movq %rcx, %rdi` BEFORE the body's `movq %rdi, 16(%rsp)` — every
        // later dereference used a scalar as a pointer), and calls or
        // fixed-scratch emitters clobber it later still. The read therefore
        // belongs at entry, before any ABI register is written: materialise it
        // into the value's own slot now and mark the parameter pre-stored so
        // the body emits nothing (both text and MachInst paths honour
        // `param_pre_stored` + no alloca slot as "no code"). Emitting the exact
        // ParamRef sequence here is code-size neutral for entry-block
        // ParamRefs and strictly safer for ParamRefs living in later blocks.
        //
        // The other unpre-stored shape — a register-homed ParamRef whose home
        // is SHARED with another parameter — cannot be materialised early
        // (the shared register still carries the other value), so its late
        // read must find the ABI register untouched; assert that no pending
        // pre-store targets it rather than emit a silent miscompile.
        {
            let mut early: Vec<(usize, Value, IrType)> = Vec::new();
            for i in 0..func.params.len() {
                let (Some(dest), Some(ty)) = (paramref_dests[i], paramref_tys[i]) else {
                    continue;
                };
                if self.state.param_pre_stored.contains(&i)
                    || gpr_prestores.iter().any(|p| p.0 == i)
                    || fp_prestores.iter().any(|p| p.0 == i)
                {
                    continue;
                }
                if self
                    .state
                    .param_alloca_slots
                    .get(i)
                    .copied()
                    .flatten()
                    .is_some()
                {
                    // The main loop stored the ABI register to the alloca
                    // slot above; the body loads from that slot.
                    continue;
                }
                let abi_reg: &'static str = match param_classes[i] {
                    ParamClass::IntReg { reg_idx } => X86_ARG_REGS[reg_idx],
                    ParamClass::FloatReg { reg_idx } => xmm_regs[reg_idx],
                    _ => continue,
                };
                if self
                    .state
                    .value_use_counts
                    .get(dest.0 as usize)
                    .copied()
                    .unwrap_or(0)
                    == 0
                {
                    continue;
                }
                if self.reg_assignments.contains_key(&dest.0) {
                    let clobbered = gpr_prestores.iter().any(|p| p.3 == abi_reg)
                        || fp_prestores.iter().any(|p| p.3 == abi_reg);
                    assert!(
                        !clobbered,
                        "x86 prologue: parameter {} of `{}` shares its register home and \
                         its incoming ABI register %{} is the pre-store target of another \
                         parameter; the late ABI read would observe the wrong value",
                        i, func.name, abi_reg
                    );
                    continue;
                }
                early.push((i, dest, ty));
            }
            if !early.is_empty() {
                for (i, dest, ty) in early {
                    if self.state.ra_config.debug_param_store {
                        lccc::cli::stderr_line(format_args!(
                            "[PRE-STORE] param {} early ABI read -> slot (dest=v{})",
                            i, dest.0
                        ));
                    }
                    self.emit_param_ref_impl(&dest, i, ty);
                    self.state.param_pre_stored.insert(i);
                }
                // The materialisation went through %rax; the parallel copy
                // below may reuse %rax as its cycle scratch, so the
                // accumulator cache must not remember the parameter there.
                self.state.reg_cache.invalidate_all();
            }
        }

        // Emit integer/pointer parameter moves as a parallel copy.  A move is
        // safe when its destination is not the current source of another
        // pending move.  If all remaining moves form a cycle, preserve one
        // source in reserved scratch %rax and continue.  This is what makes it
        // sound for register allocation to use r8/r9/rdi/rsi as parameter homes.
        if !gpr_prestores.is_empty() {
            let mut pending = gpr_prestores;
            while !pending.is_empty() {
                let ready = pending.iter().enumerate().find_map(|(idx, cand)| {
                    let dest = cand.3;
                    let clobbers_other_source = pending
                        .iter()
                        .enumerate()
                        .any(|(j, other)| j != idx && other.1 == dest);
                    (!clobbers_other_source).then_some(idx)
                });
                if let Some(idx) = ready {
                    let (param_idx, source, original_source, dest, home) = pending.remove(idx);
                    if source != dest {
                        self.state
                            .with_out_checked(|o| o.emit_instr_reg_reg("    movq", source, dest));
                    }
                    self.state.param_pre_stored.insert(param_idx);
                    self.param_source_regs.insert(home.0, original_source);
                } else {
                    // Parallel-copy cycle. RAX is excluded from allocation and
                    // is not an incoming integer argument register.
                    let source = pending[0].1;
                    self.state
                        .with_out_checked(|o| o.emit_instr_reg_reg("    movq", source, "rax"));
                    pending[0].1 = "rax";
                }
            }
        }

        // Emit the deferred FP pre-stores in a safe order (see the collection
        // above). Greedy: a param may be pre-stored only when its home register
        // is not the ABI argument register of any still-pending param — reading
        // that ABI register later would yield the overwritten home value. Cycles
        // (home(i) == ABI(j) AND home(j) == ABI(i), only possible with 3+ FP
        // params whose homes are each other's ABI registers) are broken with a
        // scratch XMM register that is no pending param's home.
        if !fp_prestores.is_empty() {
            // (param_idx, abi_idx, home_phys, dest_name, kind)
            let mut pending: Vec<(usize, usize, PhysReg, &'static str, FpPrestoreKind)> =
                fp_prestores;
            // (dest_name, kind, scratch_name)
            let mut scratch_saves: Vec<(&'static str, FpPrestoreKind, &'static str)> = Vec::new();
            while !pending.is_empty() {
                let mut progressed = false;
                let mut remaining: Vec<(usize, usize, PhysReg, &'static str, FpPrestoreKind)> =
                    Vec::new();
                for cand in &pending {
                    let (i, abi_idx, _home, dest, kind) = *cand;
                    // Unsafe if the home register IS the ABI argument register
                    // of a DIFFERENT pending param (reading that ABI register
                    // later would yield the overwritten home value). Compare
                    // names: the home is xmm2..xmm15, ABI args are xmm0..xmm7.
                    let clobbers = pending
                        .iter()
                        .any(|&(j, j_abi, _, _, _)| j != i && dest == xmm_regs[j_abi]);
                    if !clobbers {
                        self.emit_fp_prestore_move(kind, xmm_regs[abi_idx], dest);
                        self.state.param_pre_stored.insert(i);
                        progressed = true;
                    } else {
                        remaining.push(*cand);
                    }
                }
                if !progressed {
                    // Cycle: save the first pending param's ABI value to a
                    // scratch XMM register (no pending param's home), so its
                    // ABI register is free for the others; the scratch value
                    // moves to its home at the very end.
                    let (i, abi_idx, home, dest, kind) = pending[0];
                    let scratch = {
                        let mut s: Option<&'static str> = None;
                        for r in (26u8..=33).rev() {
                            let name = phys_reg_name(PhysReg(r));
                            if pending.iter().all(|&(_, _, h, _, _)| h.0 != r) {
                                s = Some(name);
                                break;
                            }
                        }
                        s
                    };
                    if let Some(scratch) = scratch {
                        self.emit_fp_prestore_move(kind, xmm_regs[abi_idx], scratch);
                        self.state.param_pre_stored.insert(i);
                        scratch_saves.push((dest, kind, scratch));
                        let _ = home;
                        pending.remove(0);
                    } else {
                        // Degenerate (every XMM is a pending home): emit directly.
                        self.emit_fp_prestore_move(kind, xmm_regs[abi_idx], dest);
                        self.state.param_pre_stored.insert(i);
                        pending.remove(0);
                    }
                } else {
                    pending = remaining;
                }
            }
            for (dest, kind, scratch) in scratch_saves {
                self.emit_fp_prestore_move(kind, scratch, dest);
            }
        }

        // ── Entry write-state seeds (the exact alias-freshness law) ────────
        // A parameter is entry-established — its home register provably
        // holds the value from the first emitted body instruction on — in
        // exactly two regimes, both known here at the end of the prologue:
        //   * pre-stored: the prologue itself emitted the establishing move
        //     (immediate callee-saved copy, ordered caller-saved parallel
        //     copy, FP pre-store, or the early ABI read), recorded in
        //     `param_pre_stored`; and
        //   * ABI-stay: the caller-homed entry prefix leaves the value in
        //     its incoming SysV integer-argument register, which IS its
        //     home, and `emit_param_ref` emits nothing for it.
        // Every other regime writes the home at its own definition site and
        // records itself through the normal definition notes.
        {
            let caller_homes = crate::backend::regalloc::x86_param_caller_homes_safe_with_config(
                func,
                &self.state.ra_config,
            );
            // SysV integer-argument register name -> home PhysReg id (rcx is
            // reserved scratch and never a home).
            let abi_home: fn(&str) -> Option<u8> = |name| match name {
                "rdi" => Some(14),
                "rsi" => Some(15),
                "rdx" => Some(16),
                "r8" => Some(12),
                "r9" => Some(13),
                _ => None,
            };
            for (i, _param) in func.params.iter().enumerate() {
                let Some(dest) = paramref_dests[i] else {
                    continue;
                };
                let Some(&home) = self.reg_assignments.get(&dest.0) else {
                    continue;
                };
                if self.state.param_pre_stored.contains(&i) {
                    self.home_write_state.insert(home.0, HomeWrite::Def(dest.0));
                    continue;
                }
                if caller_homes {
                    if let ParamClass::IntReg { reg_idx } = param_classes[i] {
                        let abi_name = X86_ARG_REGS[reg_idx];
                        if abi_home(abi_name) == Some(home.0) {
                            self.home_write_state.insert(home.0, HomeWrite::Def(dest.0));
                        }
                    }
                }
            }
        }
    }

    pub(super) fn emit_param_ref_impl(&mut self, dest: &Value, param_idx: usize, ty: IrType) {
        // Over-aligned-param homing elision: this dest's only use was the
        // elided homing store. The prologue capture is the single
        // authoritative home of the alloca; the dest itself is dead. Emit
        // nothing (its slot, if any, is never read).
        if self.state.dead_param_ref_dests.contains(&dest.0) {
            return;
        }
        if param_idx >= self.state.param_classes.len() {
            return;
        }

        // If this param was pre-stored directly to its register-allocated
        // destination during emit_store_params, the value is already in place.
        // No code needs to be emitted — the register already holds the value.
        if self.state.param_pre_stored.contains(&param_idx) {
            return;
        }

        if param_idx < self.state.param_alloca_slots.len() {
            if let Some((slot, alloca_ty, alloca_id)) = self.state.param_alloca_slots[param_idx] {
                let load_instr = Self::mov_load_for_type(alloca_ty);
                let reg = Self::load_dest_reg(alloca_ty);
                if self.state.alloca_over_align(alloca_id).is_some() {
                    // Over-aligned (>16) param alloca: the capture wrote the
                    // EFFECTIVE align_up'd address, not the raw slot base.
                    // Load from the same effective address (via %rcx) or the
                    // dest receives padding garbage and, through the homing
                    // store, writes it back over the captured value.
                    self.emit_alloca_aligned_addr_impl(slot, alloca_id);
                    self.state
                        .emit_fmt(format_args!("    {} (%rcx), {}", load_instr, reg));
                } else {
                    let sr = self.slot_ref(slot.0);
                    self.state
                        .emit_fmt(format_args!("    {} {}, {}", load_instr, sr, reg));
                }
                self.store_rax_to(dest);
                return;
            }
        }

        let xmm_regs = [
            "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7",
        ];
        let class = self.state.param_classes[param_idx];
        let stack_base: i64 = if self.state.omit_frame_pointer { 8 } else { 16 };

        match class {
            ParamClass::RegReturnBuffer { .. } => {
                // When the hidden 64-byte return buffer lives in a ZMM home,
                // every writer targets that register directly and `returns.rs`
                // moves it into `%zmm0` without materializing a frame address.
                if self.zmm_homes.contains_key(&dest.0) {
                    return;
                }
                // The hidden return pointer of a `%ymm0`/`%zmm0`-returned
                // aggregate is the address of the private frame buffer.
                self.emit_vector_ret_buffer_addr("rax");
                self.store_rax_to(dest);
            }
            ParamClass::IntReg { reg_idx } => {
                let src_reg = Self::reg_for_type(X86_ARG_REGS[reg_idx], ty);
                let load_instr = Self::mov_load_for_type(ty);
                let dest_reg = Self::load_dest_reg(ty);
                if self.state.ra_config.debug_paramref {
                    lccc::cli::stderr_line(format_args!(
                        "[PARAMREF] dest=v{} param_idx={} reg_idx={} src={} ty={:?}",
                        dest.0, param_idx, reg_idx, src_reg, ty
                    ));
                }
                // The fallback ABI read is a pinned contract: the operand is
                // the parameter's *incoming* ABI register. A caller-saved
                // pre-store of a different parameter may have copied another
                // value into the same register name (`movq %rdi, %rsi` for
                // param 0 while param 1 arrives in %sil), and copy propagation
                // must never rewrite this read through that copy — it would
                // silently substitute the wrong parameter. The marker is
                // consumed by `pin_param_abi_reads` in the text peephole.
                self.state
                    .emit_fmt(format_args!("    # LCCC_PARAM_ABI_READ {}", src_reg));
                self.state.emit_fmt(format_args!(
                    "    {} %{}, {}",
                    load_instr, src_reg, dest_reg
                ));
                self.store_rax_to(dest);
            }
            // Stay in the SSE domain: store_xmm_to copies XMM->XMM with
            // movapd, XMM->slot with movss/movsd, XMM->GPR with movd/movq,
            // and only falls back to %rax (invalidating the accumulator
            // cache) for a home that is neither register nor slot.
            ParamClass::FloatReg { reg_idx } => {
                if ty == IrType::U16 {
                    self.emit_scalar_xmm_to_gpr(xmm_regs[reg_idx], "rax", Some("eax"));
                    self.state.emit("    movzwl %ax, %eax");
                    self.store_rax_to(dest);
                } else {
                    // Width as before: only F32 moved 4 bytes; every other
                    // SSE-class scalar (F64, D32/D64 images) moved all 8.
                    let width = if ty == IrType::F32 {
                        IrType::F32
                    } else {
                        IrType::F64
                    };
                    self.store_xmm_to(dest, xmm_regs[reg_idx], width);
                }
            }
            ParamClass::StackScalar { offset } => {
                let src = stack_base + offset;
                let sr = self.slot_ref(src);
                // An XMM-homed F32/F64 loads straight into its register:
                // the %rax route (`movq 16(%rsp), %rax; movq %rax, %xmm4`)
                // paid a GPR->XMM domain crossing per stack FP parameter and
                // only survived the peephole when %rax was provably dead
                // afterwards (never for the last one before `ret`, never for
                // F32). A memory-source movss/movsd zeroes the upper lanes,
                // so no stale lane is observable, and %rax is untouched, so
                // the accumulator cache stays valid (as in store_xmm_to).
                if matches!(ty, IrType::F32 | IrType::F64) {
                    if let Some(&reg) = self.reg_assignments.get(&dest.0) {
                        if is_xmm_reg(reg) {
                            let mnemonic = if ty == IrType::F32 { "movss" } else { "movsd" };
                            self.state.emit_fmt(format_args!(
                                "    {} {}, %{}",
                                mnemonic,
                                sr,
                                phys_reg_name(reg)
                            ));
                            return;
                        }
                    }
                }
                let load_instr = Self::mov_load_for_type(ty);
                let reg = Self::load_dest_reg(ty);
                self.state
                    .emit_fmt(format_args!("    {} {}, {}", load_instr, sr, reg));
                self.store_rax_to(dest);
            }
            _ => {}
        }
    }

    pub(super) fn emit_epilogue_and_ret_impl(&mut self, frame_size: i64) {
        self.state.flush_epilogue_loc();
        // No `vzeroupper` here: whether the state this function leaves is
        // one it must clean is decided per path over the finished text
        // (`x86_vzeroupper`), not by what was emitted before this return.
        self.emit_epilogue_impl(frame_size);
        if self.state.function_return_thunk {
            // One spelling, shared with the peephole that has to know this
            // jump for the return it is.
            self.state.emit_fmt(format_args!(
                "    {}",
                crate::backend::x86_common::RETURN_THUNK_JUMP
            ));
        } else {
            self.state.emit("    ret");
        }
    }

    pub(super) fn store_instr_for_type_impl(&self, ty: IrType) -> &'static str {
        Self::mov_store_for_type(ty)
    }

    pub(super) fn load_instr_for_type_impl(&self, ty: IrType) -> &'static str {
        Self::mov_load_for_type(ty)
    }
}

/// Per-block loop-nesting depth for the PF-07 indexed-symbol-base hoist
/// decision (cheap CFG pass: back-edge detection + header-body marking,
/// mirroring `liveness::compute_loop_depth` without dragging the whole
/// dataflow along).
fn global_addr_loop_depths(func: &IrFunction, _watched: &FxHashSet<u32>) -> Vec<usize> {
    let n = func.blocks.len();
    let mut depths = vec![0usize; n];
    if n == 0 {
        return depths;
    }
    // Successor lists by block index.
    let label_to_idx: FxHashMap<u32, usize> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label.0, i))
        .collect();
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, b) in func.blocks.iter().enumerate() {
        match &b.terminator {
            Terminator::Branch(t) => {
                if let Some(&j) = label_to_idx.get(&t.0) {
                    succs[i].push(j);
                }
            }
            Terminator::CondBranch {
                true_label,
                false_label,
                ..
            } => {
                if let Some(&j) = label_to_idx.get(&true_label.0) {
                    succs[i].push(j);
                }
                if let Some(&j) = label_to_idx.get(&false_label.0) {
                    succs[i].push(j);
                }
            }
            Terminator::Switch { cases, default, .. } => {
                if let Some(&j) = label_to_idx.get(&default.0) {
                    succs[i].push(j);
                }
                for (_, l) in cases {
                    if let Some(&j) = label_to_idx.get(&l.0) {
                        succs[i].push(j);
                    }
                }
            }
            _ => {}
        }
    }
    // Back edges: t -> h where h dominates t. Compute dominators by the
    // simple iterative algorithm (blocks are few at this call site).
    let preds: Vec<Vec<usize>> = {
        let mut p: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, ss) in succs.iter().enumerate() {
            for &j in ss {
                p[j].push(i);
            }
        }
        p
    };
    let mut idom: Vec<usize> = vec![usize::MAX; n];
    if !preds[0].is_empty() {
        // Entry has predecessors (unreachable shape): fall back to depth 0.
        return depths;
    }
    idom[0] = 0;
    let mut changed = true;
    while changed {
        changed = false;
        for b in 1..n {
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] == usize::MAX {
                    continue;
                }
                new_idom = if new_idom == usize::MAX {
                    p
                } else {
                    // Intersect.
                    let mut x = new_idom;
                    let mut y = p;
                    while x != y {
                        while x > y {
                            x = idom[x];
                        }
                        while y > x {
                            y = idom[y];
                        }
                    }
                    x
                };
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }
    // Loop bodies: for each back edge t->h (h dominates t), every block that
    // can reach t without passing through h, plus h, is the loop body; bump.
    for t in 0..n {
        for &h in &succs[t] {
            // h dominates t?
            let mut x = t;
            let mut dom_ok = false;
            for _ in 0..n {
                if x == h {
                    dom_ok = true;
                    break;
                }
                if idom[x] == usize::MAX || idom[x] == x {
                    break;
                }
                x = idom[x];
            }
            if !dom_ok {
                continue;
            }
            // Reverse-reach from t stopping at h.
            let mut stack = vec![t];
            let mut body = vec![h];
            let mut in_body: FxHashSet<usize> = FxHashSet::default();
            in_body.insert(h);
            while let Some(b) = stack.pop() {
                if !in_body.insert(b) {
                    continue;
                }
                body.push(b);
                for &p in &preds[b] {
                    if !in_body.contains(&p) {
                        stack.push(p);
                    }
                }
            }
            for b in body {
                depths[b] += 1;
            }
        }
    }
    depths
}

/// Defining block of a GlobalAddr root (or of the const-offset chain that
/// ends in one), for the PF-07 depth comparison.
fn gaddr_def_block(func: &IrFunction, mut v: u32, gmap: &FxHashMap<u32, String>) -> Option<usize> {
    for _ in 0..8 {
        if gmap.contains_key(&v) {
            // Find its defining block.
            for (bi, b) in func.blocks.iter().enumerate() {
                for inst in &b.instructions {
                    if let Some(d) = inst.dest() {
                        if d.0 == v {
                            return Some(bi);
                        }
                    }
                }
            }
            return None;
        }
        // Walk the const-offset chain one step.
        let mut next: Option<u32> = None;
        for b in &func.blocks {
            for inst in &b.instructions {
                match inst {
                    Instruction::GetElementPtr { dest, base, .. } if dest.0 == v => {
                        next = Some(base.0);
                    }
                    Instruction::Copy { dest, src } if dest.0 == v => {
                        if let Operand::Value(sv) = src {
                            next = Some(sv.0);
                        }
                    }
                    _ => {}
                }
            }
        }
        v = next?;
    }
    None
}

/// SysV AMD64 XMM return-register set of a function, as a bit mask over
/// `%xmm0` (bit 0) and `%xmm1` (bit 1).
///
/// * scalar `float`/`double`/`_Decimal32`/`_Decimal64`, `_Float128`,
///   `_Complex float` (packed into `%xmm0`), and every aggregate whose
///   eightbyte classification puts exactly one SSE eightbyte in `%xmm0`
///   → `1`;
/// * `_Complex double` and two-SSE-eightbyte aggregates (`struct {double
///   a, b;}`) → `3`;
/// * everything else (integer, pointer, `void`, x87 `long double`, sret,
///   INTEGER+INTEGER aggregates, `_Complex long double`) → `0`.
///
/// `ret_eightbyte_classes` is the two-entry classification of a 9–16 byte
/// aggregate return (`[Sse, Integer]` puts eightbyte 0 in `%xmm0` and
/// eightbyte 1 in `%rax`; `[Integer, Sse]` puts eightbyte 1 in `%xmm0` —
/// SSE eightbytes are numbered from `%xmm0` in order, see
/// `emit_return_i128_to_regs_impl`).  `sets_second` marks a body that
/// routes the imaginary half / high eightbyte through
/// `SetReturnF64Second`/`SetReturnF32Second` (i.e. writes `%xmm1`).
pub(super) fn ret_xmm_mask(
    return_type: IrType,
    ret_eightbyte_classes: &[EightbyteClass],
    ret_is_f128_sse: bool,
    sets_second: bool,
) -> u32 {
    if ret_is_f128_sse {
        return 1;
    }
    // AUD-VABI-3: ONE SSE eightbyte is returned in the low half of %xmm0 no
    // matter what the IR type of the bit container is. The 8-byte vector
    // shapes carry `I64`/`U64` (they are opaque bit containers), so the type
    // match below answers 0 and every consumer of this mask -- the late text
    // peephole's FP liveness oracle (`fp_liveness.rs`) first among them --
    // then believes %xmm0 is dead across the `ret` and is entitled to delete
    // the very move that produces the return value.
    if ret_eightbyte_classes.len() == 1 && ret_eightbyte_classes[0] == EightbyteClass::Sse {
        return 1;
    }
    let mut mask = match return_type {
        IrType::F32 | IrType::F64 | IrType::D32 | IrType::D64 => 1,
        IrType::I128 | IrType::U128 => {
            let n_sse = ret_eightbyte_classes
                .iter()
                .filter(|c| **c == EightbyteClass::Sse)
                .count();
            match n_sse {
                0 => 0,
                1 => 1,
                _ => 3,
            }
        }
        _ => 0,
    };
    if sets_second {
        mask |= 3; // imaginary half in %xmm1, real half in %xmm0
    }
    mask
}

/// The `# LCCC_RET_XMM_BITS` value for a return the width cannot bound.
pub(super) const RET_XMM_BITS_UNKNOWN: u32 = 512;

/// The widest read, in bits from bit 0, a `ret` makes of each register in
/// [`ret_xmm_mask`]: a one-register vector (SSE + SSEUPs) reads its 128, 256
/// or 512 bits; a `__float128` reads 128; a scalar `float` reads 32; a
/// `double`, an SSE eightbyte (`_Complex float`, two-`float` aggregates,
/// 8-byte vectors) and either half of a two-register return read 64.
/// Anything this cannot bound -- a vector return without a vector
/// classification -- reads [`RET_XMM_BITS_UNKNOWN`].
pub(super) fn ret_xmm_bits(
    return_type: IrType,
    ret_eightbyte_classes: &[EightbyteClass],
    ret_is_f128_sse: bool,
    two_registers: bool,
    vector_return: bool,
) -> u32 {
    if let Some(bytes) = crate::common::sysv_classify::vector_reg_bytes_of(ret_eightbyte_classes) {
        return u32::try_from(bytes * 8).unwrap_or(RET_XMM_BITS_UNKNOWN);
    }
    if vector_return {
        return RET_XMM_BITS_UNKNOWN;
    }
    if ret_is_f128_sse {
        return if return_type == IrType::U16 { 16 } else { 128 };
    }
    if !ret_eightbyte_classes.is_empty() || two_registers {
        return 64;
    }
    match return_type {
        IrType::F32 | IrType::D32 => 32,
        IrType::F64 | IrType::D64 => 64,
        _ => RET_XMM_BITS_UNKNOWN,
    }
}

/// Where the next x86-64 frame slot ends: the depth, below the frame base,
/// of the lowest byte of an object of `alloc_size` bytes placed under the
/// `space` bytes already taken, at alignment `align` (0 = natural).  The
/// slot is the bytes `[-end, -end + size)`, where `size` is `alloc_size`
/// rounded to the slot granularity; `end` is the new `space`.
///
/// Granularity: a slot of at most four bytes takes four (rounding those to
/// eight would undo the frame halving that keeps deeply recursive code such
/// as PCRE2 within its stack); anything wider takes a multiple of eight.
///
/// Alignment: the frame base is `%rbp` (16-aligned) with a frame pointer.
/// Without one it is the entry `%rsp`, which is 8 modulo 16 because the
/// caller's `call` pushed the return address, so a 16-aligned object ends at
/// a depth that is 8 modulo 16 (`bias`).  The slot is the SHALLOWEST depth
/// with the right residue that holds the object: `space + size - bias`
/// rounded up, plus `bias`.  (Rounding `space + size` up and then adding 8
/// is aligned too, and was the rule until one aligned slot left the space 8
/// modulo 16 for the next: every aligned slot after the first skipped sixteen
/// free bytes, and three 16-byte vectors took 88 bytes of frame where 56
/// hold them.)
///
/// A request above 16 cannot be met statically -- the entry `%rsp` is known
/// modulo 16 only -- so such an object is padded by `align - 1` and its
/// address is computed (`alloca_alignments`); the residue chosen here is
/// then immaterial.
///
/// The block-local pool places its entries by `end(base + offset, ..)` with a
/// 16-aligned `base` (`finalize_deferred_slots`), which is consistent only if
/// the function commutes with adding a multiple of the alignment to `space`.
/// It does: `space` enters through one rounded sum.
fn frame_slot_end(space: i64, alloc_size: i64, align: i64, fpo: bool) -> i64 {
    let small = alloc_size <= 4;
    let effective_align = if align > 0 {
        align.max(8)
    } else if small {
        4
    } else {
        8
    };
    let size = if small { 4 } else { (alloc_size + 7) & !7 };
    let bias = if fpo && effective_align >= 16 { 8 } else { 0 };
    // `space + size - bias` is negative only for a four-byte object with a
    // 16-byte alignment request at the very top of the frame; it then ends
    // at depth 8, which the clamp states outright.
    let unbiased = (space + size - bias).max(0);
    (unbiased + effective_align - 1) / effective_align * effective_align + bias
}

#[cfg(test)]
mod frame_slot_end_tests {
    use super::frame_slot_end;

    const SIZES: [i64; 12] = [1, 4, 5, 8, 12, 16, 24, 32, 40, 48, 64, 100];

    fn granule(size: i64) -> i64 {
        if size <= 4 { 4 } else { (size + 7) & !7 }
    }

    /// The depth residue a 16-aligned address has under each frame base.
    fn residue(fpo: bool) -> i64 {
        if fpo { 8 } else { 0 }
    }

    #[test]
    fn a_slot_holds_its_object_below_the_space_already_taken() {
        for fpo in [false, true] {
            for align in [0, 4, 8, 16, 32, 64] {
                for size in SIZES {
                    for space in (0..=512).step_by(4) {
                        let end = frame_slot_end(space, size, align, fpo);
                        assert!(
                            end >= space + granule(size),
                            "space {space} size {size} align {align} fpo {fpo}: ends at {end}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_16_aligned_slot_has_the_residue_of_its_frame_base() {
        for fpo in [false, true] {
            for size in SIZES {
                for space in (0..=512).step_by(4) {
                    let end = frame_slot_end(space, size, 16, fpo);
                    assert_eq!(
                        end.rem_euclid(16),
                        residue(fpo),
                        "space {space} size {size} fpo {fpo}: ends at {end}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_slot_wider_than_four_bytes_is_8_aligned() {
        for fpo in [false, true] {
            for align in [0, 8] {
                for size in SIZES.into_iter().filter(|&size| size > 4) {
                    for space in (0..=512).step_by(4) {
                        assert_eq!(frame_slot_end(space, size, align, fpo) % 8, 0);
                    }
                }
            }
        }
    }

    /// No shallower depth is both aligned and deep enough: the frame carries
    /// no padding a different placement of the same object would save.
    #[test]
    fn a_slot_is_the_shallowest_that_fits() {
        for fpo in [false, true] {
            for align in [0, 8, 16] {
                for size in SIZES {
                    let step = if align > 0 {
                        align.max(8)
                    } else if size <= 4 {
                        4
                    } else {
                        8
                    };
                    for space in (0..=512).step_by(4) {
                        let end = frame_slot_end(space, size, align, fpo);
                        assert!(
                            end - step < space + granule(size),
                            "space {space} size {size} align {align} fpo {fpo}: {end} leaves \
                             a whole alignment step unused"
                        );
                    }
                }
            }
        }
    }

    /// The rule the block-local pool relies on (`finalize_deferred_slots`
    /// maps an entry by `end(base + offset, ..)` with a 16-aligned base).
    #[test]
    fn placement_commutes_with_a_16_aligned_base() {
        for fpo in [false, true] {
            for align in [0, 8, 16] {
                for size in SIZES {
                    for base in [16, 32, 48, 160, 4096] {
                        for offset in (0..=256).step_by(4) {
                            assert_eq!(
                                frame_slot_end(base + offset, size, align, fpo),
                                base + frame_slot_end(offset, size, align, fpo),
                                "base {base} offset {offset} size {size} align {align} fpo {fpo}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The pool probes the alignment shift once, with `end(0, 16, 16)`, and
    /// places 16-aligned entries at 16-aligned offsets: at those offsets the
    /// slot ends `16 + shift` below the offset, as the pool accounts for it.
    #[test]
    fn the_block_local_pool_probe_describes_every_16_aligned_offset() {
        for fpo in [false, true] {
            let shift = frame_slot_end(0, 16, 16, fpo) - 16;
            assert_eq!(shift, residue(fpo));
            for size in [16, 32] {
                for offset in (0..=512).step_by(16) {
                    assert_eq!(frame_slot_end(offset, size, 16, fpo), offset + size + shift);
                }
            }
        }
    }

    /// Three 16-byte vectors in a frame without a frame pointer: 24, 40, 56.
    /// The rule this replaces placed them at 24, 56 and 88.
    #[test]
    fn consecutive_vector_slots_are_adjacent() {
        let mut space = 0;
        let mut ends = Vec::new();
        for _ in 0..3 {
            space = frame_slot_end(space, 16, 16, true);
            ends.push(space);
        }
        assert_eq!(ends, [24, 40, 56]);

        let mut space = 0;
        let mut ends = Vec::new();
        for _ in 0..3 {
            space = frame_slot_end(space, 16, 16, false);
            ends.push(space);
        }
        assert_eq!(ends, [16, 32, 48]);
    }

    /// Slots of mixed kinds never overlap: each starts where the previous
    /// space ended or below.
    #[test]
    fn a_mixed_sequence_never_overlaps() {
        let requests = [
            (4, 0),
            (16, 16),
            (8, 0),
            (32, 16),
            (4, 0),
            (4, 0),
            (24, 16),
            (8, 8),
        ];
        for fpo in [false, true] {
            for start in [0, 8, 16, 24, 40] {
                let mut space = start;
                for (size, align) in requests {
                    let end = frame_slot_end(space, size, align, fpo);
                    // The object occupies [end - granule, end) in depth.
                    assert!(end - granule(size) >= space);
                    space = end;
                }
            }
        }
    }
}

#[cfg(test)]
mod ret_xmm_bits_tests {
    use super::*;
    use EightbyteClass::{Integer, Sse, SseUp};

    #[test]
    fn every_return_shape_reports_the_bits_its_ret_reads() {
        let w = |ty, cls: &[EightbyteClass], f128, two, vec| ret_xmm_bits(ty, cls, f128, two, vec);
        assert_eq!(w(IrType::F32, &[], false, false, false), 32, "float");
        assert_eq!(w(IrType::F64, &[], false, false, false), 64, "double");
        assert_eq!(
            w(IrType::I64, &[Sse], false, false, false),
            64,
            "two-float aggregate"
        );
        assert_eq!(
            w(IrType::F64, &[], false, true, false),
            64,
            "_Complex double halves"
        );
        assert_eq!(
            w(IrType::I128, &[Sse, Integer], false, false, false),
            64,
            "mixed pair"
        );
        assert_eq!(w(IrType::F128, &[], true, false, false), 128, "__float128");
        assert_eq!(
            w(IrType::I128, &[Sse, SseUp], false, false, true),
            128,
            "__m128d"
        );
        assert_eq!(
            w(IrType::Ptr, &[Sse, SseUp, SseUp, SseUp], false, false, true),
            256,
            "__m256d"
        );
        let zmm = [Sse, SseUp, SseUp, SseUp, SseUp, SseUp, SseUp, SseUp];
        assert_eq!(w(IrType::Ptr, &zmm, false, false, true), 512, "__m512d");
        // A __m128d whose value takes the scalar path still reads all 128.
        assert_eq!(
            w(IrType::I128, &[Sse, SseUp], false, false, false),
            128,
            "__m128d, non-SSA"
        );
        assert_eq!(
            w(IrType::Ptr, &[], false, false, true),
            RET_XMM_BITS_UNKNOWN,
            "unclassified vector"
        );
    }
}

#[cfg(test)]
mod signed_home_demand_tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, BlockId, IrConst};

    fn fixture(to_ty: IrType) -> IrFunction {
        let mut f = IrFunction::new("home_demand".into(), to_ty, vec![], false);
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    lhs: Operand::Const(IrConst::I32(-2)),
                    rhs: Operand::Const(IrConst::I32(1)),
                    ty: IrType::I32,
                },
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Value(Value(0)),
                },
                Instruction::Cast {
                    dest: Value(2),
                    src: Operand::Value(Value(1)),
                    from_ty: IrType::I32,
                    to_ty,
                },
            ],
            terminator: Terminator::Return(Some(Operand::Value(Value(2)))),
        });
        f
    }

    #[test]
    fn explicit_integer_widening_does_not_demand_a_wide_source_home() {
        for ty in [IrType::I64, IrType::U64, IrType::Ptr] {
            let (needed, _, signed) = signed_i32_home_requirements(&fixture(ty));
            assert_eq!(needed, [2].into_iter().collect());
            assert_eq!(signed, [0].into_iter().collect());
        }
    }

    #[test]
    fn raw_wide_return_still_propagates_through_copies() {
        let mut f = fixture(IrType::Ptr);
        f.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(1))));
        let (needed, _, signed) = signed_i32_home_requirements(&f);
        assert_eq!(needed, [0, 1].into_iter().collect());
        assert_eq!(signed, [0].into_iter().collect());
    }

    #[test]
    fn raw_gep_and_phi_cycle_keep_the_producer_canonical() {
        // Test the demand graph, including the non-SSA Copy cycles left by
        // phi elimination; this is analysis coverage, not execution proof.
        let mut f = fixture(IrType::I64);
        f.blocks[0].instructions.extend([
            Instruction::Phi {
                dest: Value(3),
                ty: IrType::I32,
                incoming: vec![
                    (Operand::Value(Value(1)), BlockId(0)),
                    (Operand::Value(Value(4)), BlockId(1)),
                ],
            },
            Instruction::Copy {
                dest: Value(4),
                src: Operand::Value(Value(3)),
            },
            Instruction::GetElementPtr {
                dest: Value(5),
                base: Value(2),
                offset: Operand::Value(Value(3)),
                ty: IrType::I8,
            },
        ]);
        let (needed, _, _) = signed_i32_home_requirements(&f);
        assert_eq!(needed, [0, 1, 2, 3, 4].into_iter().collect());
    }

    #[test]
    fn x87_source_demand_is_unchanged() {
        let (needed, _, _) = signed_i32_home_requirements(&fixture(IrType::F128));
        assert_eq!(needed, [0, 1, 2].into_iter().collect());
    }
}

/// Width of one prologue FP/vector pre-store move (`emit_fp_prestore_move`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FpPrestoreKind {
    F32,
    F64,
    /// A 16-byte vector parameter: the whole `%xmm`.
    V128,
    /// A 32-byte vector parameter: the whole `%ymm`.
    V256,
}

impl X86Codegen {
    /// One register-to-register move of the pre-store width. `src`/`dst`
    /// are `xmm` names; the 256-bit form renames both to their `ymm`
    /// aliases (the ABI register `xmmN` carries the value in `ymmN`).
    pub(super) fn emit_fp_prestore_move(
        &mut self,
        kind: FpPrestoreKind,
        src: &'static str,
        dst: &'static str,
    ) {
        match kind {
            // Full-register copies: the home is fresh, so its old upper
            // lanes are dead, and the reg-reg `movss`/`movsd` merge forms
            // would make the copy depend on them (no move elimination).
            FpPrestoreKind::F32 => self
                .state
                .with_out_checked(|o| o.emit_instr_reg_reg("    movaps", src, dst)),
            FpPrestoreKind::F64 => self
                .state
                .with_out_checked(|o| o.emit_instr_reg_reg("    movapd", src, dst)),
            FpPrestoreKind::V128 => self
                .state
                .with_out_checked(|o| o.emit_instr_reg_reg("    movaps", src, dst)),
            FpPrestoreKind::V256 => {
                self.state
                    .emit_fmt(format_args!("    vmovaps %y{}, %y{}", &src[1..], &dst[1..]));
            }
        }
    }
}

/// Frame size (callee-save pushes included) of a frame-pointer-less x86-64
/// function whose locals and save area need `raw_space` bytes.
///
/// There is no `push %rbp` to absorb the return address, so the frame must be
/// ≡ 8 (mod 16) for %rsp to be 16-byte aligned at every call: entry %rsp ≡ 8,
/// and `8 + frame ≡ 0`. The result is the SMALLEST such size ≥ `raw_space`
/// (`roundup16(raw_space) + 8` wasted 16 bytes, and with them a `subq`/`addq`
/// pair around one-push frames, whenever `raw_space mod 16` was in 1..=8).
/// Slot alignment mod 16 is unchanged (every candidate is ≡ 8); larger
/// alignments never came from the frame size (entry %rsp mod 32 is the
/// caller's).
///
/// A frame-less function stays at 0 — %rsp ≡ 8 is harmless without calls —
/// and pads 8 when it calls out (a misaligned call faults in callee `movaps`:
/// float_special/main segv).
fn fpo_frame_size(raw_space: i64, has_calls: bool) -> i64 {
    if raw_space <= 0 {
        return if has_calls { 8 } else { 0 };
    }
    ((raw_space + 7) & !15) + 8
}

#[inline]
fn fpo_align_new_space(space: i64, alloc: i64, effective_align: i64, fpo: bool) -> i64 {
    // FPO: the virtual frame base (rsp + frame_size) is entry %rsp,
    // which is ≡ 8 (mod 16) because the caller's CALL pushed the return
    // address. A slot assigned here at offset ≡ 0 (mod A) therefore
    // lands at ≡ 8 (mod 16) — misaligned for any A >= 16. Aligning
    // `new_space - 8` up to `effective_align` and adding 8 back
    // finds the smallest `new_space >= space + alloc` with
    // `new_space ≡ 8 (mod effective_align)` so `(entry_rsp - new_space)
    // ≡ 0 (mod effective_align)` for every power-of-two A >= 16
    // without wasting an extra A-byte gap when `space + alloc`
    // already satisfies that congruence. (rbp mode is unaffected:
    // %rbp = entry_rsp - 8 is already 16-aligned.)
    if fpo && effective_align >= 16 {
        let min_end = space + alloc;
        let adj = (min_end - 8).max(0);
        ((adj + effective_align - 1) / effective_align) * effective_align + 8
    } else {
        ((space + alloc + effective_align - 1) / effective_align) * effective_align
    }
}

/// Collect non-volatile, non-parameter allocas (size <= 16) whose sole write
/// in `func` is a parameterless `Setzero128` / `SetzeroPs128` and whose only
/// remaining uses are as the vector base operand (`args[0]`) of destructive
/// `cvtsi2ss` / `cvtsi2sd` instructions. Rematerializing zero directly into
/// `%xmm0` avoids keeping a hoisted spill slot and reloading it in loops.
fn collect_remat_zero_allocas(
    func: &IrFunction,
    volatile_allocas: &FxHashSet<u32>,
) -> FxHashSet<u32> {
    let param_allocas: FxHashSet<u32> = func.param_alloca_values.iter().map(|v| v.0).collect();
    let mut candidate_allocas: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Alloca {
                dest,
                size,
                volatile,
                ..
            } = inst
            {
                if !*volatile
                    && *size <= 16
                    && !param_allocas.contains(&dest.0)
                    && !volatile_allocas.contains(&dest.0)
                {
                    candidate_allocas.insert(dest.0);
                }
            }
        }
    }
    if candidate_allocas.is_empty() {
        return candidate_allocas;
    }

    let mut zero_defs: FxHashMap<u32, usize> = FxHashMap::default();
    let mut zero_dest_vals: FxHashMap<u32, u32> = FxHashMap::default();
    let mut cvt_reads: FxHashMap<u32, usize> = FxHashMap::default();
    let mut poisoned: FxHashSet<u32> = FxHashSet::default();
    let mut all_used_vals: FxHashSet<u32> = FxHashSet::default();

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Alloca { dest, .. } if candidate_allocas.contains(&dest.0) => {}
                Instruction::Intrinsic {
                    dest,
                    dest_ptr: Some(d),
                    op: IntrinsicOp::Setzero128 | IntrinsicOp::SetzeroPs128,
                    args,
                } if args.is_empty() && candidate_allocas.contains(&d.0) => {
                    *zero_defs.entry(d.0).or_insert(0) += 1;
                    if let Some(dv) = dest {
                        if dv.0 == d.0 {
                            poisoned.insert(d.0);
                        } else {
                            zero_dest_vals.insert(d.0, dv.0);
                        }
                    }
                }
                Instruction::Intrinsic {
                    dest,
                    dest_ptr,
                    op:
                        IntrinsicOp::CvtSi2Ss128
                        | IntrinsicOp::CvtSi2Sd128
                        | IntrinsicOp::CvtSi2Ss64_128
                        | IntrinsicOp::CvtSi2Sd64_128,
                    args,
                } => {
                    if let Some(d) = dest {
                        if candidate_allocas.contains(&d.0) {
                            poisoned.insert(d.0);
                        }
                    }
                    if let Some(dp) = dest_ptr {
                        if candidate_allocas.contains(&dp.0) {
                            poisoned.insert(dp.0);
                        }
                        all_used_vals.insert(dp.0);
                    }
                    for (idx, arg) in args.iter().enumerate() {
                        if let Operand::Value(v) = arg {
                            all_used_vals.insert(v.0);
                            if candidate_allocas.contains(&v.0) {
                                if idx == 0 {
                                    *cvt_reads.entry(v.0).or_insert(0) += 1;
                                } else {
                                    poisoned.insert(v.0);
                                }
                            }
                        }
                    }
                }
                other => {
                    if let Some(d) = other.dest() {
                        if candidate_allocas.contains(&d.0) {
                            poisoned.insert(d.0);
                        }
                    }
                    for_each_operand_in_instruction(other, |op| {
                        if let Operand::Value(v) = op {
                            all_used_vals.insert(v.0);
                            if candidate_allocas.contains(&v.0) {
                                poisoned.insert(v.0);
                            }
                        }
                    });
                    for_each_value_use_in_instruction(other, |v| {
                        all_used_vals.insert(v.0);
                        if candidate_allocas.contains(&v.0) {
                            poisoned.insert(v.0);
                        }
                    });
                }
            }
        }
        for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                all_used_vals.insert(v.0);
                if candidate_allocas.contains(&v.0) {
                    poisoned.insert(v.0);
                }
            }
        });
    }

    candidate_allocas
        .into_iter()
        .filter(|v| {
            !poisoned.contains(v)
                && zero_defs.get(v).copied() == Some(1)
                && zero_dest_vals
                    .get(v)
                    .is_none_or(|dv| !all_used_vals.contains(dv))
                && cvt_reads.get(v).copied().unwrap_or(0) >= 1
        })
        .collect()
}

/// A function containing a PERF-41 strict-reciprocal op keeps its contracted
/// SSE2 two-packet spelling under AVX-only (tests/regression/
/// check_strict_computed_recip_codegen.sh). Such a function must not carry the
/// VEX-legal marker, so `vex_promote` leaves its packed ops legacy.
fn function_pins_strict_recip_spelling(func: &IrFunction) -> bool {
    func.blocks.iter().any(|block| {
        block.instructions.iter().any(|inst| {
            matches!(
                inst,
                Instruction::Intrinsic {
                    op: IntrinsicOp::StrictRecipMulAddF64x4
                        | IntrinsicOp::StrictRecipMulAddPackedF64x4
                        | IntrinsicOp::StrictRecipMulAddPackedF64x8,
                    ..
                }
            )
        })
    })
}

#[cfg(test)]
mod vex_legal_marker_tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, BlockId, Terminator};

    fn block(label: u32, instructions: Vec<Instruction>) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
            terminator: Terminator::Return(None),
        }
    }

    fn intrinsic(op: IntrinsicOp) -> Instruction {
        Instruction::Intrinsic {
            dest: None,
            op,
            dest_ptr: None,
            args: Vec::new(),
        }
    }

    #[test]
    fn strict_reciprocal_functions_withhold_the_vex_marker() {
        for op in [
            IntrinsicOp::StrictRecipMulAddF64x4,
            IntrinsicOp::StrictRecipMulAddPackedF64x4,
            IntrinsicOp::StrictRecipMulAddPackedF64x8,
        ] {
            let mut f = IrFunction::new("t".to_string(), IrType::Void, Vec::new(), false);
            f.blocks = vec![block(0, vec![intrinsic(op)])];
            assert!(function_pins_strict_recip_spelling(&f), "{op:?} must pin");
        }
    }

    #[test]
    fn ordinary_functions_keep_the_vex_marker() {
        let mut f = IrFunction::new("t".to_string(), IrType::Void, Vec::new(), false);
        f.blocks = vec![block(0, vec![intrinsic(IntrinsicOp::VecDivF64x2)])];
        assert!(!function_pins_strict_recip_spelling(&f));
        f.blocks = vec![block(0, Vec::new())];
        assert!(!function_pins_strict_recip_spelling(&f));
    }
}

#[cfg(test)]
mod fpo_frame_size_tests {
    use super::fpo_frame_size;

    #[test]
    fn smallest_call_aligned_frame_covering_the_need() {
        for raw in 1..=4096i64 {
            for calls in [false, true] {
                let f = fpo_frame_size(raw, calls);
                assert_eq!(f % 16, 8, "raw {raw}: {f} misaligns calls");
                assert!(f >= raw, "raw {raw}: {f} too small");
                assert!(f - 16 < raw, "raw {raw}: {f} not minimal");
            }
        }
        assert_eq!(fpo_frame_size(0, false), 0);
        assert_eq!(fpo_frame_size(0, true), 8);
        assert_eq!(fpo_frame_size(-8, true), 8);
        // One push, no locals: the push alone aligns the calls.
        assert_eq!(fpo_frame_size(8, true), 8);
        assert_eq!(fpo_frame_size(9, true), 24);
        assert_eq!(fpo_frame_size(24, true), 24);
    }
}

#[cfg(test)]
mod incoming_byval_tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, BlockId, IrParam};

    fn fixture(abi_align: usize, object_align: usize) -> IrFunction {
        let mut f = IrFunction::new(
            "byval".into(),
            IrType::I64,
            vec![IrParam {
                ty: IrType::Ptr,
                noalias: false,
                struct_size: Some(24),
                struct_align: Some(abi_align),
                param_align: (object_align > abi_align).then_some(object_align),
                struct_eightbyte_classes: vec![EightbyteClass::Memory],
                fp_agg_class: None,
                is_f128_sse: false,
            }],
            false,
        );
        // The parameter need not be the first alloca (or value zero).
        f.param_alloca_values = vec![Value(9)];
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions: vec![
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::I64,
                    size: 8,
                    align: 8,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Alloca {
                    dest: Value(9),
                    ty: IrType::Ptr,
                    size: 24,
                    align: object_align,
                    volatile: false,
                    semantic_volatile: false,
                },
            ],
            terminator: Terminator::Return(None),
        });
        f
    }

    #[test]
    fn complete_byval_objects_use_the_correct_frame_base() {
        for class in [
            ParamClass::StructStack {
                offset: 64,
                size: 24,
            },
            ParamClass::LargeStructStack {
                offset: 64,
                size: 24,
            },
        ] {
            for align in [1, 8, 16, 32, 64] {
                for fpo in [false, true] {
                    let f = fixture(align, align);
                    assert_eq!(
                        incoming_byval_homes(&f, &[class], fpo)
                            .into_iter()
                            .map(|(id, slot)| (id, slot.0))
                            .collect::<FxHashMap<_, _>>(),
                        [(9, if fpo { 72 } else { 80 })].into_iter().collect()
                    );
                }
            }
        }
    }

    #[test]
    fn stronger_object_alignment_keeps_a_private_home() {
        let class = ParamClass::LargeStructStack {
            offset: 8,
            size: 24,
        };
        assert!(incoming_byval_homes(&fixture(8, 64), &[class], false).is_empty());
        assert!(incoming_byval_homes(&fixture(16, 16), &[class], false).is_empty());
    }

    #[test]
    fn references_partial_objects_and_missing_allocas_are_not_byval_homes() {
        let f = fixture(8, 8);
        for class in [
            ParamClass::LargeStructByRefReg {
                reg_idx: 0,
                size: 24,
            },
            ParamClass::StructStack {
                offset: 0,
                size: 16,
            },
            ParamClass::LargeStructStack {
                offset: -8,
                size: 24,
            },
            ParamClass::LargeStructStack {
                offset: i64::MAX - 8,
                size: 24,
            },
        ] {
            assert!(
                incoming_byval_homes(&f, &[class], false).is_empty(),
                "{class:?}"
            );
        }
        let class = ParamClass::LargeStructStack {
            offset: 0,
            size: 24,
        };
        let mut missing = f.clone();
        missing.param_alloca_values = vec![Value(99)];
        assert!(incoming_byval_homes(&missing, &[class], false).is_empty());
        let mut scalar = f;
        scalar.blocks[0].instructions.push(Instruction::ParamRef {
            dest: Value(20),
            param_idx: 0,
            ty: IrType::Ptr,
        });
        assert!(incoming_byval_homes(&scalar, &[class], false).is_empty());
    }

    #[test]
    fn invocation_reset_does_not_leak_incoming_objects() {
        let mut state = crate::backend::state::CodegenState::new();
        state.incoming_byval_slots.insert(9, StackSlot(16));
        state.reset_for_function();
        assert!(state.incoming_byval_slots.is_empty());
    }
}

/// Direction of a stack-pointer adjustment, so the two legal spellings cannot
/// be confused with each other or with an unrelated mnemonic at a call site.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum StackAdjust {
    /// `subq` -- allocate frame space (prologue).
    Allocate,
    /// `addq` -- release frame space (epilogue).
    Release,
}

impl StackAdjust {
    /// The immediate form's mnemonic, indented like every other instruction.
    ///
    /// The indentation belongs here, not at the call site: `emit_instr_imm_reg`
    /// writes the mnemonic verbatim, and this was `"subq"` while the register
    /// form below was `"    subq %r11, %rsp"`, so any frame that took the
    /// immediate path emitted a column-0 instruction inside an otherwise
    /// indented body. Nothing in the assembler cares, but every text consumer
    /// does: `tests/regression/check_seg_pointee_chain_asm.sh` finds a function
    /// body by scanning to the first line that starts in column 0, so the
    /// prologue's `subq $32, %rsp` truncated the body to two instructions and
    /// the `%fs`/`%gs` sequence it asserts was reported missing.
    fn mnemonic(self) -> &'static str {
        match self {
            Self::Allocate => "    subq",
            Self::Release => "    addq",
        }
    }

    /// The register form. Spelled out rather than formatted: the operand is
    /// `%r11` in both directions, and one template keeps the two shapes
    /// visibly identical to the CFI model that parses them.
    fn register_form(self) -> &'static str {
        match self {
            Self::Allocate => "    subq %r11, %rsp",
            Self::Release => "    addq %r11, %rsp",
        }
    }

    /// The CFI contract marker's payload: the sign repeats the direction, so
    /// the marker and the instruction cross-check each other.
    fn signed_amount(self, amount: i64) -> i64 {
        match self {
            Self::Allocate => amount,
            Self::Release => -amount,
        }
    }
}

/// Adjust `%rsp` by `amount` (always positive; the direction is the enum).
///
/// `addq/subq r64, imm` encodes a **sign-extended imm32** and nothing wider, so
/// a frame delta above `i32::MAX` has no immediate encoding at all. Deltas that
/// fit keep the one-µop immediate form; larger ones materialize the constant
/// into caller-saved `%r11` -- the scratch the ABI leaves free at both
/// adjustment points -- and use the register form:
///
/// ```text
///     movq $imm, %r11        # 6 bytes when zero-extendable, 10 above 2^32
///     subq %r11, %rsp        # 4 bytes
/// ```
///
/// `movq $imm, %r11` is the right spelling for BOTH assemblers: gas folds it to
/// `movabs`, and LCCC's own encoder (`encode_mov_imm_reg`) resolves all three
/// ranges identically -- sign-extended `C7 /0` for `[i32::MIN, i32::MAX]`, the
/// *zero-extending* 32-bit `B8+rd` form (6 bytes, not 10) for
/// `(i32::MAX, 2^32)`, and `B8+rd io` above that. Spelling it `movabsq` would
/// forfeit the middle range's shorter encoding.
///
/// The register form is invisible to `cfi_synth`'s immediate-delta rule, so the
/// emitter STATES the delta instead of leaving it to be re-derived: the
/// `# LCCC_STACK_ADJUST` marker below is a contract with
/// `backend::cfi_synth::materialized_stack_adjustments`, which prefers the
/// marker, falls back to the textual `mov` + `add/sub` relation, and refuses to
/// describe the frame when the two disagree. That adjacency is also what keeps
/// the synthesized CFA exact for the giant-frame functions this path exists
/// for.
fn emit_stack_adjust_x86(
    state: &mut crate::backend::state::CodegenState,
    direction: StackAdjust,
    amount: i64,
) {
    debug_assert!(amount > 0, "stack adjustment must be positive: {amount}");
    if i32::try_from(amount).is_ok() {
        state
            .out
            .emit_instr_imm_reg(direction.mnemonic(), amount, "rsp");
    } else {
        state.emit_fmt(format_args!(
            "    # LCCC_STACK_ADJUST {}",
            direction.signed_amount(amount)
        ));
        state.with_out_checked(|o| o.emit_instr_imm_reg("    movq", amount, "r11"));
        state.emit(direction.register_form());
    }
}

/// Allocate `size` bytes below `%rsp` in a function whose frame pointer is
/// already established.
///
/// This is the frame-pointer twin of [`emit_fpo_stack_alloc_x86`], and it
/// differs from it for two reasons -- both of which used to be an ad-hoc copy
/// of the probe loop inline in `emit_prologue_impl`, which cost correctness in
/// one direction and code size in the other:
///
/// * **The stack-clash probe obeys its flag.** The inline copy probed
///   unconditionally, so `-fno-stack-clash-protection` (the default, and what
///   GCC 16 does for the same source) was silently ignored: a 3 GiB frame paid
///   786 432 page faults and faulted in 3 GiB of stack before the first
///   statement ran, and a giant frame could not execute on a machine without
///   that much memory. The probe now runs exactly when it is asked for.
/// * **The probe is a loop, not an unrolled sequence.** With `%rbp`
///   established the CFA comes from `%rbp` (`cfi_synth`), so `%rsp` never has
///   to be statically known and one 8-instruction loop serves any size. The
///   FPO form must unroll because there the CFA is tracked through `%rsp` at
///   every PC; unrolling here would emit 786 432 `subq`/`orl` pairs for a
///   3 GiB frame. Small frames keep the unrolled form: it needs no scratch
///   register, no branch, and stays inside the instruction cache.
///
/// The net movement is recorded with the same `# LCCC_STACK_ADJUST` marker
/// `emit_stack_adjust_x86` uses, so the text-level audits track `%rsp` through
/// the prologue without understanding the loop.
fn emit_fp_stack_alloc_x86(state: &mut crate::backend::state::CodegenState, size: i64) {
    if size <= 0 {
        return;
    }
    const PAGE_SIZE: i64 = 4096;
    /// Below this many pages the unrolled probe is smaller than the loop and
    /// strictly faster; above it the loop bounds the prologue at a dozen
    /// instructions. 16 pages = 64 KiB, one sixteenth of a typical 1 MiB
    /// L2 line budget for `.text`.
    const UNROLL_LIMIT: i64 = 16 * PAGE_SIZE;

    if !state.stack_clash_protection || size <= PAGE_SIZE {
        emit_stack_adjust_x86(state, StackAdjust::Allocate, size);
        return;
    }
    if size <= UNROLL_LIMIT {
        let mut left = size;
        while left > PAGE_SIZE {
            state.with_out_checked(|o| o.emit_instr_imm_reg("    subq", PAGE_SIZE, "rsp"));
            state.emit("    orl $0, (%rsp)");
            left -= PAGE_SIZE;
        }
        state.with_out_checked(|o| o.emit_instr_imm_reg("    subq", left, "rsp"));
        state.emit("    orl $0, (%rsp)");
        return;
    }
    // `%r11` is the loop counter and is dead at this point: the prologue has
    // not emitted anything that reads it, and the register allocator never
    // allocates it across the prologue.
    let probe_label = state.fresh_label("stack_probe");
    state.with_out_checked(|o| o.emit_instr_imm_reg("    movq", size, "r11"));
    state.out.emit_named_label(&probe_label);
    state.with_out_checked(|o| o.emit_instr_imm_reg("    subq", PAGE_SIZE, "rsp"));
    state.emit("    orl $0, (%rsp)");
    state.with_out_checked(|o| o.emit_instr_imm_reg("    subq", PAGE_SIZE, "r11"));
    state.with_out_checked(|o| o.emit_instr_imm_reg("    cmpq", PAGE_SIZE, "r11"));
    state.out.emit_jcc_label("    ja", &probe_label);
    // Tail: `size % PAGE_SIZE`, or a full page when `size` is a multiple of it.
    state.emit("    subq %r11, %rsp");
    state.emit("    orl $0, (%rsp)");
    state.emit_fmt(format_args!("    # LCCC_STACK_ADJUST {size}"));
}

/// Allocate `size` bytes on `%rsp` in an FPO prologue. When
/// `-fstack-clash-protection` is active and `size > 4096`, unroll 4096-byte
/// page probes so `cfi_synth` maintains an exact static `%rsp` CFA at every PC.
fn emit_fpo_stack_alloc_x86(state: &mut crate::backend::state::CodegenState, mut size: i64) {
    if size <= 0 {
        return;
    }
    const PAGE_SIZE: i64 = 4096;
    if state.stack_clash_protection {
        while size > PAGE_SIZE {
            state.with_out_checked(|o| o.emit_instr_imm_reg("    subq", PAGE_SIZE, "rsp"));
            state.emit("    orl $0, (%rsp)");
            size -= PAGE_SIZE;
        }
        if size > 0 {
            state.with_out_checked(|o| o.emit_instr_imm_reg("    subq", size, "rsp"));
            state.emit("    orl $0, (%rsp)");
        }
    } else {
        emit_stack_adjust_x86(state, StackAdjust::Allocate, size);
    }
}

/// Whether `inst` moves a 16-byte value through an XMM register: a call
/// taking or returning a `_Float128` or a 16-byte vector, a vector
/// intrinsic, or one of the F128 sign-bit helpers.
///
/// A function with any such instruction carries 128-bit values in the XMM
/// regime -- produced by `movdqu %xmm0, slot`, consumed by `movdqu slot,
/// %xmm0` -- and its typed 128-bit Load/Store keep the matching 16-byte
/// relay.  Every other function's 128-bit values are integers in the
/// GPR-pair regime and relay as two 8-byte halves
/// (`X86Codegen::i128_pair_relay`).  The split is per function because the
/// IR carries both kinds as `I128`/`U128`; mixing the two widths on one slot
/// is what defeats store forwarding, in either direction.
fn instruction_has_xmm128_traffic(inst: &Instruction) -> bool {
    match inst {
        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
            info.ret_is_f128_sse
                || info.ret_is_vector128
                || info.struct_arg_is_f128_sse.iter().any(|&is_f128| is_f128)
        }
        Instruction::Intrinsic { op, .. } => {
            op.is_vector_op()
                || matches!(
                    op,
                    IntrinsicOp::F128Fabs | IntrinsicOp::F128Neg | IntrinsicOp::F128Copysign
                )
        }
        _ => false,
    }
}

/// 128-bit values that are loaded through a pointer only to be stored again:
/// the dest of a non-volatile 128-bit `Load` whose address is not one of this
/// function's own locals and whose every use is the stored value of a
/// non-volatile 128-bit `Store`.
///
/// These are block copies (`*d = *s`, a swap, a struct field assignment).
/// They keep the 16-byte SSE relay inside a pair-relay function: the value
/// never reaches a GPR pair, the copy is one load and one store instead of
/// two and two, and a source reached through a pointer is not a slot this
/// function has just written in halves.  A local's slot is exactly that, so
/// a load from a local stays on the pair relay.
///
/// The address space of either end does not matter, and a segment-qualified
/// end makes the classification load-bearing rather than a saving: those
/// accesses are always emitted as one `movdqu`, whatever the function's
/// relay.  The aggregate copies of `__seg_gs`/`__seg_fs` objects are lowered
/// to exactly such 16-byte chunks (`lowering/seg_copy.rs`), and a chunk read
/// from ordinary memory as two halves and then written through the segment
/// reloaded its slot with one 16-byte load -- two 8-byte stores feeding a
/// 16-byte load, which the store buffer cannot forward
/// (`tests/bench/k_seg_gs_copy.c`: 9698 instructions per pass against 7970
/// with the chunk classified here, Callgrind).
fn collect_i128_block_copies(func: &IrFunction) -> FxHashSet<u32> {
    let wide = |ty: IrType| matches!(ty, IrType::I128 | IrType::U128);
    let instructions = || func.blocks.iter().flat_map(|block| &block.instructions);
    let locals: FxHashSet<u32> = instructions()
        .filter_map(|inst| match inst {
            Instruction::Alloca { dest, .. } => Some(dest.0),
            _ => None,
        })
        .collect();
    let mut copies: FxHashSet<u32> = instructions()
        .filter_map(|inst| match inst {
            Instruction::Load {
                dest,
                ptr,
                ty,
                volatile,
                ..
            } if wide(*ty) && !*volatile && !locals.contains(&ptr.0) => Some(dest.0),
            _ => None,
        })
        .collect();
    if copies.is_empty() {
        return copies;
    }
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                // Stored as the value: the one use a block copy has.  Used
                // as the address: not a copy.
                Instruction::Store {
                    ptr, ty, volatile, ..
                } if wide(*ty) && !*volatile => {
                    copies.remove(&ptr.0);
                }
                other => other.for_each_used_value(|id| {
                    copies.remove(&id);
                }),
            }
        }
        block.terminator.for_each_used_value(|id| {
            copies.remove(&id);
        });
    }
    copies
}

/// Vector-typed operands in the guard slot of a masked reduction step (the
/// vectorizer's hoisted preheader splat, or a copy of it). A scalar guard —
/// a constant or an I32 SSA value — is never a vector value, so membership in
/// the copy-propagated vector-value set is the exact classification, robust
/// to any later pass routing the splat through a `Copy`.
fn collect_masked_guard_splats(func: &IrFunction) -> FxHashSet<u32> {
    let guards: Vec<u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::Intrinsic { op, args, .. } => {
                match op.masked_guard_arg_index().and_then(|i| args.get(i)) {
                    Some(Operand::Value(v)) => Some(v.0),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect();
    if guards.is_empty() {
        return FxHashSet::default();
    }
    let vector_values = crate::backend::regalloc::collect_vector_values(func);
    guards
        .into_iter()
        .filter(|g| vector_values.contains(g))
        .collect()
}

/// The guard splats defined directly by a 32-bit-lane broadcast of the
/// constant 0. A copy of one is not recognised, which is fail-safe: the
/// emitter then treats it as a general vector guard (compare + and).
fn collect_zero_splats(func: &IrFunction, guards: &FxHashSet<u32>) -> FxHashSet<u32> {
    use crate::ir::intrinsics::IntrinsicOp as O;
    if guards.is_empty() {
        return FxHashSet::default();
    }
    func.blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::Intrinsic {
                dest: Some(d),
                op: O::VecBroadcastI32x4 | O::VecBroadcastI32x8,
                args,
                ..
            } if guards.contains(&d.0)
                && matches!(args.first(), Some(Operand::Const(c)) if c.to_i64() == Some(0)) =>
            {
                Some(d.0)
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod narrow_call_arg_sign_cast_tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, BlockId, CallInfo, Terminator};

    /// `void f(int x) { hit((unsigned)x); <extra> }` with the cast in Value(2).
    fn func(arg_ty: IrType, extra: Vec<Instruction>, term: Terminator) -> IrFunction {
        let mut f = IrFunction::new("f".into(), IrType::Void, vec![], false);
        let mut instructions = vec![
            Instruction::ParamRef {
                dest: Value(1),
                param_idx: 0,
                ty: IrType::I32,
            },
            Instruction::Cast {
                dest: Value(2),
                src: Operand::Value(Value(1)),
                from_ty: IrType::I32,
                to_ty: IrType::U32,
            },
            Instruction::Call {
                func: "hit".into(),
                info: CallInfo {
                    args: vec![Operand::Value(Value(2))],
                    arg_types: vec![arg_ty],
                    return_type: IrType::Void,
                    num_fixed_args: 1,
                    ..Default::default()
                },
            },
        ];
        instructions.extend(extra);
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions,
            terminator: term,
        });
        f
    }

    #[test]
    fn a_cast_read_only_as_a_narrow_argument_needs_no_extension() {
        for ty in [IrType::U32, IrType::I32, IrType::U16, IrType::I8] {
            let f = func(ty, vec![], Terminator::Return(None));
            assert!(sign_casts_read_only_as_call_args(&f).contains(&2), "{ty:?}");
        }
    }

    #[test]
    fn any_other_reader_keeps_the_extension() {
        // A 64-bit argument slot reads bits 32..63.
        let f = func(IrType::U64, vec![], Terminator::Return(None));
        assert!(!sign_casts_read_only_as_call_args(&f).contains(&2));
        // A second, non-argument use: a 64-bit GEP index.
        let gep = Instruction::GetElementPtr {
            dest: Value(3),
            base: Value(1),
            offset: Operand::Value(Value(2)),
            ty: IrType::I32,
        };
        let f = func(IrType::U32, vec![gep], Terminator::Return(None));
        assert!(!sign_casts_read_only_as_call_args(&f).contains(&2));
        // A terminator use (the returned value).
        let f = func(
            IrType::U32,
            vec![],
            Terminator::Return(Some(Operand::Value(Value(2)))),
        );
        assert!(!sign_casts_read_only_as_call_args(&f).contains(&2));
        // A call that reads the value twice, once through a 64-bit slot.
        let call = Instruction::Call {
            func: "wide".into(),
            info: CallInfo {
                args: vec![Operand::Value(Value(2)), Operand::Value(Value(2))],
                arg_types: vec![IrType::U32, IrType::U64],
                return_type: IrType::Void,
                num_fixed_args: 2,
                ..Default::default()
            },
        };
        let f = func(IrType::U32, vec![call], Terminator::Return(None));
        assert!(!sign_casts_read_only_as_call_args(&f).contains(&2));
    }
}

#[cfg(test)]
mod xmm128_traffic_tests {
    use super::*;
    use crate::ir::reexports::CallInfo;

    fn call(info: CallInfo) -> Instruction {
        Instruction::Call {
            func: "callee".into(),
            info,
        }
    }

    /// The instructions that put a 16-byte value in an XMM register: these
    /// keep a function's typed 128-bit Load/Store on the 16-byte relay.
    #[test]
    fn f128_and_vector_calls_and_intrinsics_are_xmm128_traffic() {
        assert!(instruction_has_xmm128_traffic(&call(CallInfo {
            ret_is_f128_sse: true,
            ..Default::default()
        })));
        assert!(instruction_has_xmm128_traffic(&call(CallInfo {
            ret_is_vector128: true,
            ..Default::default()
        })));
        assert!(instruction_has_xmm128_traffic(&call(CallInfo {
            struct_arg_is_f128_sse: vec![false, true],
            ..Default::default()
        })));
        assert!(instruction_has_xmm128_traffic(&Instruction::CallIndirect {
            func_ptr: Operand::Value(Value(1)),
            info: CallInfo {
                ret_is_f128_sse: true,
                ..Default::default()
            },
        }));
        for op in [
            IntrinsicOp::F128Neg,
            IntrinsicOp::F128Fabs,
            IntrinsicOp::F128Copysign,
            IntrinsicOp::VecLoadI32x4,
        ] {
            assert!(
                instruction_has_xmm128_traffic(&Instruction::Intrinsic {
                    dest: Some(Value(2)),
                    op,
                    dest_ptr: None,
                    args: vec![Operand::Value(Value(1))],
                }),
                "{op:?}"
            );
        }
    }

    /// Integer code -- including calls that pass or return `__int128` in
    /// GPR pairs and 128-bit integer arithmetic -- is not.
    #[test]
    fn integer_i128_code_is_not_xmm128_traffic() {
        assert!(!instruction_has_xmm128_traffic(&call(CallInfo {
            args: vec![Operand::Value(Value(1))],
            arg_types: vec![IrType::U128],
            return_type: IrType::U128,
            struct_arg_is_f128_sse: vec![false],
            num_fixed_args: 1,
            ..Default::default()
        })));
        assert!(!instruction_has_xmm128_traffic(&Instruction::BinOp {
            dest: Value(3),
            op: IrBinOp::Mul,
            lhs: Operand::Value(Value(1)),
            rhs: Operand::Value(Value(2)),
            ty: IrType::U128,
        }));
        assert!(!instruction_has_xmm128_traffic(&Instruction::Load {
            dest: Value(3),
            ptr: Value(1),
            ty: IrType::U128,
            seg_override: AddressSpace::Default,
            volatile: false,
        }));
        // A scalar intrinsic moves nothing through a vector register.
        assert!(!instruction_has_xmm128_traffic(&Instruction::Intrinsic {
            dest: Some(Value(2)),
            op: IntrinsicOp::Crc32_64,
            dest_ptr: None,
            args: vec![Operand::Value(Value(1)), Operand::Value(Value(1))],
        }));
    }

    fn copy_function(insts: Vec<Instruction>, result: Option<Operand>) -> IrFunction {
        use crate::ir::reexports::{BasicBlock, BlockId, Terminator};
        let mut func = IrFunction::new("copies".into(), IrType::Void, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: insts,
            terminator: Terminator::Return(result),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        func
    }

    fn load128(dest: u32, ptr: u32) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty: IrType::U128,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn store128(val: u32, ptr: u32) -> Instruction {
        Instruction::Store {
            val: Operand::Value(Value(val)),
            ptr: Value(ptr),
            ty: IrType::U128,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn pointer_param(dest: u32, index: usize) -> Instruction {
        Instruction::ParamRef {
            dest: Value(dest),
            param_idx: index,
            ty: IrType::Ptr,
        }
    }

    /// `*d = *s` and a swap: every loaded value is only stored again.
    #[test]
    fn a_value_loaded_through_a_pointer_and_only_stored_is_a_block_copy() {
        let func = copy_function(
            vec![
                pointer_param(1, 0),
                pointer_param(2, 1),
                load128(3, 1),
                load128(4, 2),
                store128(4, 1),
                store128(3, 2),
                store128(3, 1),
            ],
            None,
        );
        let copies = collect_i128_block_copies(&func);
        assert!(copies.contains(&3) && copies.contains(&4), "{copies:?}");
        assert_eq!(copies.len(), 2);
    }

    /// A chunk of a `__seg_gs` aggregate copy, in every direction: segment to
    /// segment, ordinary memory to segment, segment to ordinary memory.  The
    /// segment end is always one `movdqu`, so the other end must be too.
    #[test]
    fn segment_qualified_copies_are_block_copies() {
        let seg_load = |dest: u32, ptr: u32| Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty: IrType::I128,
            seg_override: AddressSpace::SegGs,
            volatile: false,
        };
        let seg_store = |val: u32, ptr: u32| Instruction::Store {
            val: Operand::Value(Value(val)),
            ptr: Value(ptr),
            ty: IrType::I128,
            seg_override: AddressSpace::SegGs,
            volatile: false,
        };
        let func = copy_function(
            vec![
                pointer_param(1, 0),
                pointer_param(2, 1),
                seg_load(3, 1),
                seg_store(3, 2),
                load128(4, 1),
                seg_store(4, 2),
                seg_load(5, 1),
                store128(5, 2),
            ],
            None,
        );
        assert_eq!(
            collect_i128_block_copies(&func),
            [3, 4, 5].into_iter().collect::<FxHashSet<u32>>()
        );

        // A volatile segment store is an ordinary reader: the value is not
        // promised to stay in one piece.
        let volatile_store = Instruction::Store {
            val: Operand::Value(Value(3)),
            ptr: Value(2),
            ty: IrType::I128,
            seg_override: AddressSpace::SegGs,
            volatile: true,
        };
        let func = copy_function(
            vec![
                pointer_param(1, 0),
                pointer_param(2, 1),
                load128(3, 1),
                volatile_store,
            ],
            None,
        );
        assert!(collect_i128_block_copies(&func).is_empty());
    }

    /// Anything that reads the value as an integer, a load from one of the
    /// function's own locals, and volatile accesses are not.
    #[test]
    fn computed_local_and_volatile_values_are_not_block_copies() {
        let local = Instruction::Alloca {
            dest: Value(9),
            ty: IrType::U128,
            size: 16,
            align: 16,
            volatile: false,
            semantic_volatile: false,
        };
        let arithmetic = Instruction::BinOp {
            dest: Value(5),
            op: crate::ir::reexports::IrBinOp::Add,
            lhs: Operand::Value(Value(3)),
            rhs: Operand::Value(Value(3)),
            ty: IrType::U128,
        };
        let volatile_load = Instruction::Load {
            dest: Value(6),
            ptr: Value(2),
            ty: IrType::U128,
            seg_override: AddressSpace::Default,
            volatile: true,
        };
        let func = copy_function(
            vec![
                pointer_param(1, 0),
                pointer_param(2, 1),
                local,
                load128(3, 1),
                arithmetic,
                store128(3, 2),
                volatile_load,
                store128(6, 1),
                load128(8, 9),
                store128(8, 1),
            ],
            None,
        );
        assert!(collect_i128_block_copies(&func).is_empty());

        // Returned, or used as an address: read as an integer after all.
        let returned = copy_function(
            vec![pointer_param(1, 0), load128(3, 1), store128(3, 1)],
            Some(Operand::Value(Value(3))),
        );
        assert!(collect_i128_block_copies(&returned).is_empty());
        let as_address = copy_function(
            vec![
                pointer_param(1, 0),
                load128(3, 1),
                load128(4, 1),
                store128(4, 3),
            ],
            None,
        );
        assert_eq!(
            collect_i128_block_copies(&as_address),
            [4].into_iter().collect::<FxHashSet<u32>>()
        );
    }

    #[test]
    fn collect_remat_zero_allocas_selects_only_clean_cvtsi2_readers() {
        use crate::ir::reexports::{BasicBlock, BlockId};
        let mut func = IrFunction::new("f".into(), IrType::Void, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
            instructions: vec![
                // Clean zero alloca feeding CvtSi2Ss128
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::F32,
                    size: 16,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: Some(Value(10)),
                    op: IntrinsicOp::SetzeroPs128,
                    dest_ptr: Some(Value(1)),
                    args: vec![],
                },
                Instruction::Alloca {
                    dest: Value(2),
                    ty: IrType::F32,
                    size: 16,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::CvtSi2Ss128,
                    dest_ptr: Some(Value(2)),
                    args: vec![
                        Operand::Value(Value(1)),
                        Operand::Const(crate::ir::reexports::IrConst::I32(7)),
                    ],
                },
                // Disqualified: also read by Punpcklbw128 (must remain hoisted!)
                Instruction::Alloca {
                    dest: Value(3),
                    ty: IrType::I128,
                    size: 16,
                    align: 16,
                    volatile: false,
                    semantic_volatile: false,
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::Setzero128,
                    dest_ptr: Some(Value(3)),
                    args: vec![],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::CvtSi2Sd128,
                    dest_ptr: Some(Value(2)),
                    args: vec![
                        Operand::Value(Value(3)),
                        Operand::Const(crate::ir::reexports::IrConst::I32(9)),
                    ],
                },
                Instruction::Intrinsic {
                    dest: None,
                    op: IntrinsicOp::Punpcklbw128,
                    dest_ptr: Some(Value(2)),
                    args: vec![Operand::Value(Value(3)), Operand::Value(Value(2))],
                },
            ],
            terminator: Terminator::Return(None),
        });
        let remat = super::collect_remat_zero_allocas(&func, &FxHashSet::default());
        assert!(remat.contains(&1));
        assert!(!remat.contains(&3));
    }

    #[test]
    fn fpo_slot_alignment_congruence() {
        // Entry %rsp is 8 mod 16, so FPO slots with align >= 16 must satisfy
        // new_space ≡ 8 (mod align) without wasting a 16-byte gap when space +
        // alloc already ends at 8 mod align.
        assert_eq!(super::fpo_align_new_space(0, 16, 16, true), 24);
        assert_eq!(super::fpo_align_new_space(8, 16, 16, true), 24);
        assert_eq!(super::fpo_align_new_space(24, 16, 16, true), 40);
        assert_eq!(super::fpo_align_new_space(24, 64, 16, true), 88);
        assert_eq!(super::fpo_align_new_space(88, 64, 16, true), 152);
        assert_eq!(super::fpo_align_new_space(0, 32, 32, true), 40);
        assert_eq!(super::fpo_align_new_space(0, 16, 16, false), 16);
        assert_eq!(super::fpo_align_new_space(24, 16, 16, false), 48);
    }
}
