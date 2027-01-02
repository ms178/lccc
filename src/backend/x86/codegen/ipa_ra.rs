//! Interprocedural register allocation (IPA-RA) for x86-64.
//!
//! The SysV ABI lets every callee destroy `%rax %rcx %rdx %rsi %rdi %r8-%r11`,
//! so a value live across a call needs a callee-saved home (a `push`/`pop`
//! pair) or a stack slot. When the callee is code this translation unit
//! emitted, binds locally, and provably never writes some of those
//! registers, the caller may keep values in them across the call for free.
//! GCC does this by default at `-O2` (`-fipa-ra`); `hot_web_loop` keeps its
//! four accumulators in `%rcx/%rsi/%r8/%r9` across `helper()` there, while
//! LCCC saturated `%rbx/%r12-%r15/%rbp` and spilled the cold values.
//!
//! # Contract
//!
//! 1. **Summaries.** After a function's final emission its text is scanned
//!    ([`text_clobbers`]). A destination-writing instruction (`mov`/
//!    `movabs`/`lea`, the two-operand ALU operations, the shift/rotate
//!    family, `imul` two/three-operand, the zero/sign-extend spellings,
//!    the bit scans/encodings, the BMI1/2 destination-last forms,
//!    `shld`/`shrd`, `pop`, the `setCC`/`cmovCC` families, ...)
//!    writes only its destination register ([`dest_only_family`]);
//!    `cmp`/`test`/`push` write no GP register; every other instruction
//!    contributes every general-purpose register it mentions (reads are
//!    over-approximated as writes: a callee reads without writing only its
//!    argument registers, which the call site's staging writes anyway).
//!    The implicit writes of the instructions that have them are always
//!    added (string ops, `div`, `cqto`, `cpuid`, ...). A call or tail jump
//!    to a summarized function contributes its summary.
//!    Anything the scanner cannot classify exactly -- an unlisted mnemonic,
//!    an indirect call or jump, a call to an unsummarized symbol, bytes
//!    emitted into a text section, section stacking -- yields no summary.
//!    Only functions that bind locally and contain no inline assembly are
//!    summarized ([`summarizable`]); recursion yields no summary because a
//!    function's own summary does not exist while it is scanned.
//! 2. **Keep set.** For a caller whose every call point is a direct call of
//!    the restricted shape ([`call_staging`]: register-only scalar arguments,
//!    no stack arguments, not variadic, no sret, no static chain) to a
//!    summarized callee, the keep set is
//!    `pool ∩ {%rsi,%rdi,%r8,%r9,%r10,%r11} \ ⋃(staged argument registers ∪ callee summary)`
//!    ([`IpaRaState::keep_set`]). Those registers survive every call the
//!    function makes, so the allocator treats them as callee-saved registers
//!    that cost no save/restore. The staged argument registers stay in the
//!    subtraction on purpose: the IPA fill homes a kept value in a register
//!    WITHOUT a slot copy, so a staging `mov` into that register would
//!    destroy the value and nothing after the call could restore it.
//!    `%r10`/`%r11` are candidates too (GCC's `-fipa-ra` keeps every
//!    caller-saved register the callee does not write), except where an
//!    emitter writes them RAW outside the allocator's model:
//!    `SetStaticChain`/`RestoreApplyResult` for `%r10` and the far-slot
//!    `emit_save_acc_impl` staging for `%r11` ([`IpaRaState::keep_set`]
//!    lists the exact conditions). The caller-saved POOL is left as it was,
//!    so ordinary allocation does not change; only the keep set (and the
//!    IPA fill it feeds) drops the hazard families. `__builtin_apply` and
//!    `__builtin_setjmp` are call points (`instruction_is_call_point`): the
//!    former performs a real indirect call and both stage through
//!    `%r10`/`%r11`. The callee summary and the post-peephole `verify`
//!    re-derive the callee side from the final text and fail closed on any
//!    growth; every hand-written call model in the late peephole already
//!    treats the kept registers as READ at every call, which is the
//!    conservative reading of "preserved".
//! 3. **Markers.** Each call of such a function carries
//!    `# LCCC_IPA_KEEP <mask>`; the peephole oracles model the call as
//!    reading (and, via the ABI clobber set, writing) the kept registers
//!    (`peephole::passes::liveness::call_markers`).
//! 4. **Verification.** The summaries are predicted from the pre-peephole
//!    text, so after the whole-module peephole and TLS lowering
//!    [`verify`] recomputes every summary from the FINAL text and re-checks
//!    every caller's calls. A callee whose final clobbers exceed its
//!    prediction in a keep candidate, or a caller with a call the record
//!    does not cover or whose keep set meets a callee's final clobbers, is
//!    reported; the driver regenerates the module with those functions
//!    excluded, and finally with IPA-RA off, so a violated assumption can
//!    never reach the output.
//!
//! Kill switch: `CCC_DISABLE_PASSES=ipa_ra`; `CCC_DEBUG_RA` traces the
//! verify rounds. Disabled under `-pg` / `-finstrument-
//! functions` / patchable function entries (runtime-patched code, as GCC).

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::intrinsics::IntrinsicOp;
use crate::ir::reexports::{CallInfo, Instruction, IrFunction, IrModule};

// Canonical GP family bits (the peephole numbering, `REG_NAMES`).
const RAX: u16 = 1 << 0;
const RCX: u16 = 1 << 1;
const RDX: u16 = 1 << 2;
const RBX: u16 = 1 << 3;
const RSP: u16 = 1 << 4;
const RBP: u16 = 1 << 5;
const RSI: u16 = 1 << 6;
const RDI: u16 = 1 << 7;
const R8: u16 = 1 << 8;
const R9: u16 = 1 << 9;
const R10: u16 = 1 << 10;
const R11: u16 = 1 << 11;
/// SysV AMD64 caller-saved general-purpose families.
pub(crate) const SYSV_CALLER_SAVED: u16 = RAX | RCX | RDX | RSI | RDI | R8 | R9 | R10 | R11;
/// Families a caller may keep live across a call (see the module contract).
///
/// The argument registers outside the fixed-scratch set (`%rax/%rcx/%rdx`)
/// plus `%r10`/`%r11`: GCC's `-fipa-ra` keeps every caller-saved GP register
/// the callee does not write. `keep_set` subtracts the staged argument
/// registers, the callee summaries and the raw-emitter hazards, so a
/// `call_staging`-qualifying call (direct, register-only scalar arguments,
/// no stack arguments) never writes a register that remains in the set.
const KEEP_CANDIDATES: u16 = RSI | RDI | R8 | R9 | R10 | R11;
/// SysV GP argument registers in order.
const ARG_ORDER: [u16; 6] = [RDI, RSI, RDX, RCX, R8, R9];
/// The keep candidates with their allocator `PhysReg` ids (x86-64 numbering:
/// 10=r11, 11=r10, 12=r8, 13=r9, 14=rdi, 15=rsi).
pub(crate) const KEEP_PHYS: [(u16, u8); 6] = [
    (R11, 10),
    (R10, 11),
    (R8, 12),
    (R9, 13),
    (RDI, 14),
    (RSI, 15),
];

/// Allocator pool (`PhysReg` ids) to family bits, keep candidates only.
pub(crate) fn pool_families(pool: &[crate::backend::regalloc::PhysReg]) -> u16 {
    KEEP_PHYS
        .iter()
        .filter(|(_, id)| pool.iter().any(|r| r.0 == *id))
        .fold(0, |m, (f, _)| m | f)
}

/// Return a stable callee-first order for a direct-call dependency graph.
/// `deps[caller]` contains function indices that the caller invokes. A
/// post-order DFS makes every acyclic callee available before its caller's
/// prologue asks for an IPA-RA summary. Cycles are deliberately not broken
/// with synthetic summaries: the DFS emits the strongly connected component
/// in stable order, and the existing fail-closed summary lookup leaves its
/// recursive members unsummarized.
pub(crate) fn callee_first_order(deps: &[Vec<usize>]) -> Vec<usize> {
    let mut state = vec![0u8; deps.len()];
    let mut order = Vec::with_capacity(deps.len());
    for root in 0..deps.len() {
        if state[root] != 0 {
            continue;
        }
        // Use an explicit stack rather than recursive Rust calls: generated
        // modules can contain a very long helper chain, and ordering must not
        // turn that valid input into a compiler stack overflow.
        let mut stack = vec![(root, 0usize)];
        state[root] = 1;
        while let Some((index, next)) = stack.last_mut() {
            if *next == deps[*index].len() {
                state[*index] = 2;
                order.push(*index);
                stack.pop();
                continue;
            }
            let callee = deps[*index][*next];
            *next += 1;
            if callee >= deps.len() || state[callee] != 0 {
                // A state-1 edge is a recursive back edge. Do not recurse
                // indefinitely; the first member encountered in the cycle
                // remains the one whose missing summary poisons the chain.
                continue;
            }
            state[callee] = 1;
            stack.push((callee, 0));
        }
    }
    order
}

/// Module-scoped IPA-RA state, owned by the x86-64 code generator.
#[derive(Default)]
pub(crate) struct IpaRaState {
    enabled: bool,
    /// Emitted symbol -> predicted caller-saved clobber families.
    summaries: FxHashMap<String, u16>,
    /// Summarized symbols in callee-first emission order. The generator uses a
    /// stable post-order over direct local calls, so acyclic dependencies are
    /// normally available before the caller is allocated. Missing summaries
    /// still degrade to the un-optimized allocation, and recursive, indirect,
    /// escaped, external, or unclassified calls remain fail-closed.
    order: Vec<String>,
    /// Functions whose summaries a previous verification rejected.
    poisoned_callees: FxHashSet<String>,
    /// Functions whose keep sets a previous verification rejected.
    poisoned_callers: FxHashSet<String>,
    /// `CCC_DEBUG_RA`: report summarization decisions.
    trace: bool,
    /// Caller -> (keep families, callee symbols its calls name).
    records: FxHashMap<String, (u16, Vec<String>)>,
    /// Symbols whose final binding the `IrFunction` does not decide (see
    /// [`module_opaque_symbols`]); never summarized.
    opaque_symbols: FxHashSet<String>,
}

/// Symbols whose link-time binding is decided outside their `IrFunction`,
/// so the emitted body need not be what a direct call reaches:
/// - `#pragma weak f` and a weak redeclaration after the definition land in
///   `symbol_attrs` (emitted as `.weak f`), not in `IrFunction::is_weak`; a
///   strong definition elsewhere then replaces the body at link time;
/// - a `symbol_attrs` visibility that is not hidden/internal/protected;
/// - any identifier named by top-level asm (`asm(".weak f")`, `.set`, ...),
///   matched under its C name and its asm label.
pub(crate) fn module_opaque_symbols(module: &IrModule) -> FxHashSet<String> {
    let mut out: FxHashSet<String> = module
        .symbol_attrs
        .iter()
        .filter(|(_, is_weak, vis)| {
            *is_weak
                || !matches!(
                    vis.as_deref(),
                    None | Some("hidden" | "internal" | "protected")
                )
        })
        .map(|(name, _, _)| name.clone())
        .collect();
    let is_ident = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$');
    let tokens: FxHashSet<&str> = module
        .toplevel_asm
        .iter()
        .flat_map(|a| a.split(|c: char| !is_ident(c)))
        .filter(|t| !t.is_empty())
        .collect();
    out.extend(tokens.iter().map(|t| (*t).to_string()));
    out.extend(
        module
            .asm_labels
            .iter()
            .filter(|(_, label)| tokens.contains(label.as_str()))
            .map(|(name, _)| name.clone()),
    );
    out
}

/// Whether a direct call made BY the module being emitted is guaranteed
/// to execute the callee's emitted text in that module — the soundness
/// precondition for summarizing the callee and keeping caller-saved
/// registers across the call:
///
/// - internal linkage (`is_static`) and the non-interposable visibilities
///   (`hidden`, `internal`, `protected`) always bind locally;
/// - default-visibility global definitions do in non-PIC output (static
///   link resolution) and in PIE executables: the executable is the first
///   object in its own dynamic scope, ahead of LD_PRELOAD and of its
///   dependencies, so its own definitions are never preempted;
/// - a DSO's default-visibility definitions never do: an executable or
///   earlier DSO can interpose them at load time;
/// - PIC output that is neither a PIE executable nor a DSO (a `-fPIC`
///   relocatable whose final link is unknown) is refused: the text will
///   live in a scope the caller also sees, so it cannot be assumed local.
///
/// A wrong `true` here is a correctness hole (a summary for text the call
/// never executes); a wrong `false` only forfeits the optimization, so the
/// predicate errs on the safe side.
pub(crate) fn call_binds_locally(
    is_static: bool,
    visibility: Option<&str>,
    pic_mode: bool,
    pie_mode: bool,
    shared_lib: bool,
) -> bool {
    is_static
        || matches!(visibility, Some("hidden" | "internal" | "protected"))
        || !pic_mode
        || (pie_mode && !shared_lib)
}

/// The call targets of `text` whose summary `text_clobbers` needs: external
/// (not a local label or `@PLT`-less callee of its own), not
/// `__stack_chk_fail`, not `*`-indirect, and not summarized yet. Mirrors
/// `target_clobbers`'s treatment so the trace names exactly the symbols a
/// missing summary blocked on.
fn missing_callee_summaries(text: &str, summaries: &FxHashMap<String, u16>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        for insn in line.split(';') {
            let insn = insn.trim();
            let Some(ops) = insn
                .strip_prefix("call ")
                .or_else(|| insn.strip_prefix("callq "))
            else {
                continue;
            };
            let ops = ops.trim();
            if ops.is_empty() || ops.starts_with('.') || ops.starts_with('*') {
                continue;
            }
            let sym = ops.strip_suffix("@PLT").unwrap_or(ops);
            if sym == "__stack_chk_fail" {
                continue;
            }
            if !summaries.contains_key(sym) && !out.iter().any(|s| s == sym) {
                out.push(sym.to_string());
            }
        }
    }
    out
}

/// Keep-candidate families an emitter may write RAW somewhere in `func`,
/// outside the allocator's model. A kept value lives in its register
/// without a slot copy, so such a write would destroy it; the family is
/// therefore dropped from the keep set (only from the keep set -- the
/// caller-saved pool feeds ordinary allocation and stays as it was).
///
/// * `%r10`: `SetStaticChain` loads the nested-function static chain into
///   `%r10` right before a chain call, and `RestoreApplyResult` stages its
///   block pointer through `%r10`. The allocator's own
///   `reserve_static_chain_reg` protects its pools, but the IPA fill places
///   tenants straight from `ipa_regs`, which that reservation does not
///   filter.
/// * `%r11`: `emit_save_acc_impl` parks the accumulator in `%r11` before a
///   far-slot access whenever some value is homed in `%rdx`. The save is
///   reached only from the const-offset trait-default path for
///   Indirect/Overaligned slot bases — that is, only in a body with a
///   memory access — and `%rdx` is homeable in exactly the bodies WITHOUT
///   i128 operations (wide bodies withdraw the `%rax:%rdx` accumulator
///   pair from the pool), so `has_memory_access &&
///   !x86_body_has_i128_ops` is the exact reachability predicate, not an
///   over-approximation.
///   The other raw writers cannot meet a kept value: indirect
///   calls and retpolines (`call *%r10`, `emit_retpoline_call`) make `keep_set`
///   return nothing, `DoBuiltinApply` and `BuiltinSetjmp` are call points (see
///   `liveness::instruction_is_call_point`), and the over-aligned parameter
///   capture, the stack probe and the giant-frame adjustment all write in the
///   prologue or epilogue, before the first or after the last kept value.
fn raw_scratch_hazards(func: &IrFunction) -> u16 {
    let mut hazards = 0u16;
    if crate::backend::stack_layout::func_sets_static_chain(func) {
        hazards |= R10;
    }
    let mut has_memory_access = false;
    for inst in func.blocks.iter().flat_map(|b| &b.instructions) {
        match inst {
            Instruction::Intrinsic {
                op: IntrinsicOp::RestoreApplyResult,
                ..
            } => hazards |= R10,
            Instruction::Load { .. }
            | Instruction::Store { .. }
            | Instruction::AtomicLoad { .. }
            | Instruction::AtomicStore { .. }
            | Instruction::AtomicRmw { .. }
            | Instruction::AtomicCmpxchg { .. } => has_memory_access = true,
            _ => {}
        }
    }
    if has_memory_access && !crate::backend::regalloc::x86_body_has_i128_ops(func) {
        hazards |= R11;
    }
    hazards
}

impl IpaRaState {
    pub(crate) fn new(
        enabled: bool,
        poisoned_callees: FxHashSet<String>,
        poisoned_callers: FxHashSet<String>,
        trace: bool,
    ) -> Self {
        Self {
            enabled,
            poisoned_callees,
            poisoned_callers,
            trace,
            ..Self::default()
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Exclude `symbols` from summarization ([`module_opaque_symbols`]).
    pub(crate) fn with_opaque_symbols(mut self, symbols: FxHashSet<String>) -> Self {
        self.opaque_symbols = symbols;
        self
    }

    /// Record the summary of a function whose final emission is `text`.
    pub(crate) fn note_function_emitted(
        &mut self,
        func: &IrFunction,
        binds_locally: bool,
        text: &str,
    ) {
        if !self.enabled
            || !summarizable(func, binds_locally)
            || self.poisoned_callees.contains(&func.name)
            || self.opaque_symbols.contains(&func.name)
        {
            return;
        }
        let summaries = &self.summaries;
        let Some(mask) = text_clobbers(text, &|s| summaries.get(s).copied()) else {
            if self.trace {
                // Usually a callee emitted later than its caller (one pass,
                // no fixpoint); otherwise an unclassified body instruction.
                let missing = missing_callee_summaries(text, summaries);
                lccc::cli::stderr_line(format_args!(
                    "[IPA-RA] {} not summarized: {}",
                    func.name,
                    if missing.is_empty() {
                        "unclassified body instruction".to_string()
                    } else {
                        format!("missing callee summaries {}", missing.join(", "))
                    }
                ));
            }
            return;
        };
        if self.summaries.insert(func.name.clone(), mask).is_none() {
            self.order.push(func.name.clone());
        }
    }

    /// The keep set of `func` (family bits) given the keep candidates its
    /// caller-saved pool holds, and the callees its calls name; `(0, [])`
    /// when any call point disqualifies the function.
    pub(crate) fn keep_set(&self, func: &IrFunction, pool_fams: u16) -> (u16, Vec<String>) {
        if !self.enabled || self.poisoned_callers.contains(&func.name) {
            return (0, Vec::new());
        }
        let mut keep = KEEP_CANDIDATES & pool_fams & !raw_scratch_hazards(func);
        let mut callees: Vec<String> = Vec::new();
        for inst in func.blocks.iter().flat_map(|b| &b.instructions) {
            if keep == 0 {
                return (0, Vec::new());
            }
            if !crate::backend::liveness::instruction_is_call_point(inst) {
                continue;
            }
            let Instruction::Call { func: name, info } = inst else {
                return (0, Vec::new());
            };
            // Inline-expanded memcpy/memset are call points with their own
            // register traffic (`rep movsb`, staging), not calls.
            if crate::backend::generation::inline_memcpy_len(name, info).is_some()
                || crate::backend::generation::x86_inline_memset_len(name, info).is_some()
            {
                return (0, Vec::new());
            }
            let (Some(staging), Some(clobbers)) = (call_staging(info), self.summaries.get(name))
            else {
                return (0, Vec::new());
            };
            // A register this call's argument staging writes cannot hold a
            // kept value across it: the IPA fill homes a tenant in the
            // register WITHOUT a slot copy (that is the point of the keep
            // set), so a later staging `mov` into it destroys the tenant and
            // the post-call reload reads a slot that was never written. The
            // S11 window dataflow cannot repair that after the fact -- it
            // classifies the home stale, which is exactly the reload that
            // fails. So the staging mask is subtracted for the WHOLE
            // function: a tenant's live range is not known here, and the
            // cheapest sound rule is the function-wide exclusion.
            keep &= !(staging | clobbers);
            if !callees.contains(name) {
                callees.push(name.clone());
            }
        }
        if callees.is_empty() || keep == 0 {
            return (0, Vec::new());
        }
        (keep, callees)
    }

    /// Remember the keep set the final emission of `caller` relied on.
    pub(crate) fn record(&mut self, caller: &str, keep: u16, callees: Vec<String>) {
        if keep == 0 {
            self.records.remove(caller);
        } else {
            self.records.insert(caller.to_string(), (keep, callees));
        }
    }
}

/// A function whose emitted code is the code every direct call reaches:
/// defined here, not interposable/replaceable, and free of inline assembly
/// (opaque text, possibly runtime-patched).
pub(crate) fn summarizable(func: &IrFunction, binds_locally: bool) -> bool {
    binds_locally
        && !func.is_declaration
        && !func.is_weak
        && !func.is_naked
        && !func.is_gnu_inline_def
        && !func
            .blocks
            .iter()
            .flat_map(|b| &b.instructions)
            .any(|i| matches!(i, Instruction::InlineAsm { .. }))
}

/// GP argument registers a call of the restricted shape stages (family
/// bits), or `None` when the call's lowering may touch more registers than
/// its leading argument registers: stack arguments (`%r11` relay, dynamic
/// realignment), by-value aggregates (copy loops), sret, variadic (`%al`),
/// fastcall/regparm, and non-scalar values.
pub(crate) fn call_staging(info: &CallInfo) -> Option<u16> {
    if info.calling_convention != crate::common::types::CallingConvention::Default
        || info.is_variadic
        || info.is_sret
        || info.is_fastcall
        || info.regparm.is_some()
        || info.ret_is_f128_sse
        || info.struct_arg_is_f128_sse.iter().any(|&b| b)
        || info.arg_types.len() != info.args.len()
        || info.struct_arg_sizes.iter().any(Option::is_some)
    {
        return None;
    }
    let scalar_gp = |t: &IrType| {
        matches!(
            t,
            IrType::I8
                | IrType::I16
                | IrType::I32
                | IrType::I64
                | IrType::U8
                | IrType::U16
                | IrType::U32
                | IrType::U64
                | IrType::Ptr
        )
    };
    let mut gp = 0usize;
    let mut fp = 0usize;
    for t in &info.arg_types {
        if scalar_gp(t) {
            gp += 1;
        } else if matches!(t, IrType::F32 | IrType::F64) {
            fp += 1;
        } else {
            return None;
        }
    }
    let ret_ok = info.return_type == IrType::Void
        || scalar_gp(&info.return_type)
        || matches!(info.return_type, IrType::F32 | IrType::F64);
    if gp > 6 || fp > 8 || !ret_ok {
        return None;
    }
    Some(ARG_ORDER[..gp].iter().fold(0, |m, r| m | r))
}

/// GP family of a `%name` register spelling. `Ok(None)` for registers
/// outside the general-purpose file (vector, mask, x87, segment, `%rip`,
/// APX `%r16`-`%r31`, which no keep set contains); `Err` for an unknown
/// spelling (fail closed).
fn family_of(name: &str) -> Result<Option<u16>, ()> {
    let f = match name {
        "rax" | "eax" | "ax" | "al" | "ah" => RAX,
        "rcx" | "ecx" | "cx" | "cl" | "ch" => RCX,
        "rdx" | "edx" | "dx" | "dl" | "dh" => RDX,
        "rbx" | "ebx" | "bx" | "bl" | "bh" => RBX,
        "rsp" | "esp" | "sp" | "spl" => RSP,
        "rbp" | "ebp" | "bp" | "bpl" => RBP,
        "rsi" | "esi" | "si" | "sil" => RSI,
        "rdi" | "edi" | "di" | "dil" => RDI,
        "rip" | "st" | "fs" | "gs" | "cs" | "ds" | "es" | "ss" => return Ok(None),
        _ => {
            let vector = ["xmm", "ymm", "zmm", "mm"].iter().any(|p| {
                name.strip_prefix(p)
                    .is_some_and(|d| d.parse::<u8>().is_ok())
            });
            let mask =
                name.len() == 2 && name.starts_with('k') && name.as_bytes()[1].is_ascii_digit();
            if vector || mask {
                return Ok(None);
            }
            let Some(rest) = name.strip_prefix('r') else {
                return Err(());
            };
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let suffix = &rest[digits.len()..];
            let Ok(n) = digits.parse::<u8>() else {
                return Err(());
            };
            if !matches!(suffix, "" | "d" | "w" | "b" | "l") {
                return Err(());
            }
            return match n {
                8..=15 => Ok(Some(1 << n)),
                16..=31 => Ok(None),
                _ => Err(()),
            };
        }
    };
    Ok(Some(f))
}

/// Families every `%register` in `ops` names, or `None` for an unknown
/// spelling.
fn mentioned_families(ops: &str) -> Option<u16> {
    let mut mask = 0u16;
    let mut rest = ops;
    while let Some(p) = rest.find('%') {
        let after = &rest[p + 1..];
        let len = after
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(after.len());
        if let Some(f) = family_of(&after[..len]).ok()? {
            mask |= f;
        }
        rest = &after[len..];
    }
    Some(mask)
}

/// `true` when `mnem` is one of the string instructions (`movs`, `stos`,
/// `lods`, `scas`, `cmps`, optional size suffix) in its operand-less form.
fn is_string_op(mnem: &str, ops: &str) -> bool {
    let (stem, suffix) = if mnem.len() == 5 {
        mnem.split_at(4)
    } else {
        (mnem, "")
    };
    matches!(stem, "movs" | "stos" | "lods" | "scas" | "cmps")
        && matches!(suffix, "" | "b" | "w" | "l" | "q")
        && ops.is_empty()
}

/// Implicit GP writes of `mnem` (registers it writes without naming them),
/// `Some(0)` for an instruction known to have none, `None` for anything not
/// classified (fail closed).
fn implicit_writes(mnem: &str, ops: &str) -> Option<u16> {
    if is_string_op(mnem, ops) {
        return Some(RAX | RCX | RSI | RDI);
    }
    let implicit = match mnem {
        "cqto" | "cqo" | "cltd" | "cdq" | "cwtd" | "cwd" => RDX,
        "cltq" | "cdqe" | "cwtl" | "cwde" | "cbtw" | "cbw" => RAX,
        "div" | "divb" | "divw" | "divl" | "divq" | "idiv" | "idivb" | "idivw" | "idivl"
        | "idivq" | "mul" | "mulb" | "mulw" | "mull" | "mulq" => RAX | RDX,
        "imul" | "imulb" | "imulw" | "imull" | "imulq" if !ops.contains(',') => RAX | RDX,
        "cmpxchg" | "cmpxchgb" | "cmpxchgw" | "cmpxchgl" | "cmpxchgq" => RAX,
        "cmpxchg8b" | "cmpxchg16b" => RAX | RDX,
        "cpuid" => RAX | RBX | RCX | RDX,
        "rdtsc" | "xgetbv" => RAX | RDX,
        "rdtscp" => RAX | RCX | RDX,
        "syscall" => RAX | RCX | R11,
        "lahf" => RAX,
        "fnstsw" | "fstsw" if ops.is_empty() => RAX,
        "leave" | "leaveq" => RBP | RSP,
        "pcmpestri" | "pcmpistri" | "vpcmpestri" | "vpcmpistri" => RCX,
        "xbegin" => RAX,
        _ => {
            return no_implicit_gp_write(mnem).then_some(0);
        }
    };
    Some(implicit)
}

/// Mnemonics that write no general-purpose register they do not name. The
/// implicit-write table in [`implicit_writes`] is consulted first, so a
/// prefix here never admits one of its entries (`mul` vs `mulq`, `cmp` vs
/// `cmpxchg`, `lea` vs `leave`, `mov` vs the string form `movsq`).
fn no_implicit_gp_write(m: &str) -> bool {
    const PREFIXES: &[&str] = &[
        // integer ALU, moves, bit manipulation
        "mov",
        "lea",
        "add",
        "adc",
        "sub",
        "sbb",
        "and",
        "or",
        "xor",
        "not",
        "neg",
        "inc",
        "dec",
        "cmp",
        "test",
        "shl",
        "shr",
        "sal",
        "sar",
        "rol",
        "ror",
        "rcl",
        "rcr",
        "bt",
        "bsf",
        "bsr",
        "bswap",
        "set",
        "cmov",
        "push",
        "pop",
        "xchg",
        "xadd",
        "imul",
        "lzcnt",
        "tzcnt",
        "bextr",
        "blsi",
        "blsmsk",
        "blsr",
        "bzhi",
        "pdep",
        "pext",
        "rorx",
        "sarx",
        "shlx",
        "shrx",
        "mulx",
        "crc32",
        "nop",
        "endbr",
        "ud2",
        "int3",
        "pause",
        "lfence",
        "mfence",
        "sfence",
        "prefetch",
        "clflush",
        "clwb",
        "cld",
        "std",
        "clc",
        "stc",
        "cmc",
        // SSE / AVX arithmetic, conversion and data movement
        "mul",
        "div",
        "min",
        "max",
        "sqrt",
        "rcp",
        "rsqrt",
        "ucomi",
        "comi",
        "cvt",
        "unpck",
        "shuf",
        "blend",
        "round",
        "dp",
        "insertps",
        "extractps",
        "hadd",
        "hsub",
        "addsub",
        "lddqu",
        "aes",
        "sha",
        "ldmxcsr",
        "stmxcsr",
        "emms",
        // explicit-destination reads of hardware state
        "rdrand",
        "rdseed",
        "rdfsbase",
        "rdgsbase",
    ];
    // AVX/SSE `v...` and `p...` families that write only operands they name
    // (xmm/ymm, or an explicit GPR destination such as `vpmovmskb`'s). The
    // list is the census of every such mnemonic the x86 backend can emit
    // (verified across the benchmark corpus); it is fail-closed, so a `v`/
    // `p` mnemonic outside it is unclassified and refuses the summary, the
    // same as any other unknown mnemonic - never assumed clean.
    const SIMD_FAMILIES: &[&str] = &[
        "vadd",
        "vsub",
        "vmul",
        "vdiv",
        "vsqrt",
        "vround",
        "vmin",
        "vmax",
        "vfmadd",
        "vfmsub",
        "vfnmadd",
        "vfnmsub",
        "vcmp",
        "vcvt",
        "vtest",
        "vmov",
        "vextract",
        "vinsert",
        "vbroadcast",
        "vpbroadcast",
        "vpshuf",
        "vperm",
        "vpalignr",
        "vblend",
        "vshuf",
        "vzeroall",
        "vzeroupper",
        "vpxor",
        "vpor",
        "vpand",
        "vand",
        "vor",
        "vxor",
        "vpadd",
        "vpsub",
        "vpmul",
        "vpmadd",
        "vpsad",
        "vpavg",
        "vpmax",
        "vpmin",
        "vpcmpeq",
        "vpcmpgt",
        "vpcmp",
        "vpsl",
        "vpsr",
        "vpsra",
        "vpacks",
        "vpackus",
        "vpunpck",
        "vunpck",
        "vpmovsx",
        "vpmovzx",
        "vpmovmskb",
        "pxor",
        "pand",
        "pshuf",
        "padd",
        "psub",
        "pmul",
        "pmax",
        "pmin",
        "pavg",
        "pcmpeq",
        "pcmpgt",
        "packs",
        "packus",
        "punpck",
        "pmovsx",
        "pmovzx",
        "psll",
        "psrl",
        "psrad",
        "popcnt",
    ];
    // VMX/SEV/TDX system instructions share the `v`/`p` prefixes and do
    // write unnamed state; tabled deny-list.
    const DENY: &[&str] = &[
        "vmcall",
        "vmclear",
        "vmfunc",
        "vmlaunch",
        "vmptrld",
        "vmptrst",
        "vmread",
        "vmresume",
        "vmwrite",
        "vmxoff",
        "vmxon",
        "vmrun",
        "vmload",
        "vmsave",
        "vmmcall",
        "vmgexit",
        "pconfig",
        "pvalidate",
        "psmash",
        "pcmpestrm",
        "pcmpistrm",
    ];
    if DENY.contains(&m) {
        return false;
    }
    // x87 (`f...`): the x87 ALU encodes only st(i), memory and constants, so
    // no x87 form can write a GP register it does not name; the no-operand
    // `fnstsw`/`fstsw` (AX) is tabled explicitly in `implicit_writes` and is
    // consulted before this fallback.
    if matches!(m.as_bytes().first(), Some(b'f')) {
        return true;
    }
    (matches!(m.as_bytes().first(), Some(b'v' | b'p'))
        && SIMD_FAMILIES.iter().any(|p| m.starts_with(p)))
        || PREFIXES.iter().any(|p| m.starts_with(p))
}

/// The clobber contribution of a call/jump target: a local label is this
/// function's own code (scanned in place); a summarized symbol contributes
/// its summary; `__stack_chk_fail` never returns; anything else is unknown.
fn target_clobbers(target: &str, lookup: &dyn Fn(&str) -> Option<u16>) -> Option<u16> {
    if target.starts_with('.') {
        return Some(0);
    }
    let sym = target.strip_suffix("@PLT").unwrap_or(target);
    if sym == "__stack_chk_fail" {
        return Some(0);
    }
    lookup(sym)
}

/// For 2-operand (or 1-operand) destination-writing instructions, return the
/// family of the destination register — the only GP register the instruction
/// writes. Source operands are reads. Returns `Some(0)` for read-only
/// instructions (`cmp`/`test`/`push`/`bt`: the operand(s) are never written
/// to a GP register) and `None` for mnemonics where the conservative
/// all-mentioned mask is required (`xchg`/`xadd`/`cmpxchg`/`mulx`: both
/// operands, or implicit registers, are written).
///
/// The table below is the census of every destination-writing mnemonic the
/// x86-64 backend and the text peepholes emit: the plain moves, `lea`, the
/// two-operand ALU operations, the 1-operand `not`/`neg`/`inc`/`dec`/
/// `bswap`, `pop`, the shift/rotate family (`sal` spelling and the
/// `rol`/`ror` register rotates included), the zero/sign-extend spellings
/// (`movzb*`/`movzw*`/`movsb*`/`movsw*`/`movsl*`, `movabs`, `movzx`/
/// `movsx`/`movsxd`), the bit scans and encodings (`bsf`/`bsr`/
/// `popcnt`/`lzcnt`/`tzcnt`/`crc32`), the BMI1/BMI2 destination-LAST
/// three-operand forms (`andn`/`bextr`/`bzhi`/`pdep`/`pext`/`shlx`/`shrx`/
/// `sarx`/`rorx`/`blsi`/`blsmsk`/`blsr`), the double shifts (`shld`/
/// `shrd`), the memory bit-test-and-modify forms (`bts`/`btr`/`btc`) and
/// the `setCC`/`cmovCC` families. It is fail-closed: a mnemonic outside the
/// table yields `None` and the caller keeps the all-mentioned mask, never a
/// smaller summary than the true write set.
///
/// This is *more precise* than the contract's conservative fallback (treat
/// every mention as a write): `xor %rdi,%rax` writes only `%rax`, and
/// `movzbl (%r11),%esi` only reads `%r11`, so the keep analysis can retain
/// `%rdi`/`%r11` across a call to a callee whose text contains those
/// instructions — exactly GCC's `-fipa-ra` behavior.
fn dest_only_family(mnem: &str, ops: &str) -> Option<u16> {
    // The x86 condition codes, in every spelling the assembler accepts
    // (each condition plus its alternate name). `setCC` carries NO size
    // suffix — its trailing letters are the condition — so it is matched
    // BEFORE the generic size strip, which would otherwise eat the
    // condition of `setb`/`setc`/`setl`. A `cmovCC` ends condition-then-
    // size (`cmovneq`), so it is matched AFTER the strip, which leaves
    // exactly the condition.
    if let Some(cc) = mnem.strip_prefix("set") {
        if !cc.is_empty() && is_condition_code(cc) {
            return dest_family_of_last_operand(ops);
        }
    }
    // Strip the operation-size suffix.
    let stem = mnem
        .strip_suffix('q')
        .or_else(|| mnem.strip_suffix('l'))
        .or_else(|| mnem.strip_suffix('w'))
        .or_else(|| mnem.strip_suffix('b'))
        .unwrap_or(mnem);
    if let Some(cc) = stem.strip_prefix("cmov") {
        if !cc.is_empty() && is_condition_code(cc) {
            return dest_family_of_last_operand(ops);
        }
    }
    match stem {
        // Read-only: neither operand is written to a GP register. `cmp`/
        // `test` set flags only; `push` writes the stack (RSP is not
        // caller-saved) and reads its operand; `bt` only samples a bit.
        "cmp" | "test" | "push" | "bt" => return Some(0),
        // `imul` with a single operand (`imul %reg`) is the 1-operand form:
        // the destination is the implicit RAX:RDX pair, not the named
        // register. The implicit-write table handles it; use the conservative
        // path here. `mulx` writes BOTH named destinations (and reads %rdx),
        // so it must stay on the all-mentioned path too.
        "imul" if !ops.contains(',') => return None,
        // Destination-only: the operand after the last comma (or the sole
        // operand for 1-operand forms) is the only GP register written.
        "mov" | "movabs" | "lea" | "add" | "adc" | "sub" | "sbb" | "and" | "or" | "xor" | "not"
        | "neg" | "inc" | "dec" | "shl" | "shr" | "sar" | "sal" | "rol" | "ror" | "rcl" | "rcr"
        | "imul" | "bswap" | "pop" | "bsf" | "bsr" | "popcnt" | "lzcnt" | "tzcnt" | "crc32"
        | "shld" | "shrd" | "andn" | "bextr" | "bzhi" | "pdep" | "pext" | "shlx" | "shrx"
        | "sarx" | "rorx" | "blsi" | "blsmsk" | "blsr" | "bts" | "btr" | "btc" | "movzx"
        | "movsx" | "movsxd" => {}
        // Extended-move stems whose size-stripped spelling collides with an
        // operand-less string move (`movsb`, `movsw`, `movsl`, `movsq`):
        // dest-only only in the two-operand spelling; the string form falls
        // through to the all-mentioned path, where `is_string_op` adds the
        // implicit RSI/RDI writes.
        "movzb" | "movzw" | "movsb" | "movsw" | "movsl" if ops.contains(',') => {}
        // Everything else (xchg, xadd, cmpxchg, div, mul, mulx, …): the
        // conservative all-mentioned mask is needed.
        _ => return None,
    }
    dest_family_of_last_operand(ops)
}

/// The x86 condition codes in their `setCC`/`cmovCC` spellings: every
/// condition plus the assembler's alternate names (`b`/`c`/`nae`,
/// `e`/`z`, `p`/`pe`, `np`/`po`, …). Unknown condition spellings fail
/// closed to the conservative mask.
fn is_condition_code(cc: &str) -> bool {
    matches!(
        cc,
        "o" | "no"
            | "b"
            | "c"
            | "nae"
            | "nb"
            | "nc"
            | "ae"
            | "e"
            | "z"
            | "ne"
            | "nz"
            | "be"
            | "na"
            | "nbe"
            | "a"
            | "s"
            | "ns"
            | "p"
            | "pe"
            | "np"
            | "po"
            | "l"
            | "nge"
            | "nl"
            | "ge"
            | "le"
            | "ng"
            | "nle"
            | "g"
    )
}

/// The GP family of the operand after the last comma (or the sole operand
/// for 1-operand forms) — the destination of every instruction class in
/// [`dest_only_family`]. A memory destination writes no GP register (its
/// base/index registers are reads).
fn dest_family_of_last_operand(ops: &str) -> Option<u16> {
    let dst = ops.rsplit(',').next()?.trim();
    if !dst.starts_with('%') {
        return Some(0);
    }
    let after = &dst[1..];
    let len = after
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(after.len());
    family_of(&after[..len]).ok()?
}

/// GP families one instruction writes, or `None` when it is not classified.
fn insn_writes(t: &str, lookup: &dyn Fn(&str) -> Option<u16>) -> Option<u16> {
    let mut s = t.trim();
    for p in [
        "lock ", "rep ", "repe ", "repz ", "repne ", "repnz ", "notrack ",
    ] {
        if let Some(r) = s.strip_prefix(p) {
            s = r.trim_start();
        }
    }
    let (mnem, ops) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
    let ops = ops.trim();
    let named = mentioned_families(ops)?;
    match mnem {
        "call" | "callq" => {
            // TLS descriptor call: the TLSDESC ABI preserves every register
            // except %rax.
            if ops.starts_with('*') {
                return (ops.contains("@TLSCALL(%rax)")).then_some(RAX);
            }
            target_clobbers(ops, lookup)
        }
        // The return, in its `-mfunction-return=thunk-extern` spelling.  The
        // thunk hands the caller every register a `ret` would: it is patched
        // over, or jumped to, at any return of any function, so it cannot own
        // a scratch register.  GCC's `-fipa-ra` summarises such a callee the
        // same way (`check_return_thunk_parity.py`).
        "jmp" if s == crate::backend::x86_common::RETURN_THUNK_JUMP => Some(0),
        "jmp" | "jmpq" => {
            if ops.starts_with('*') {
                return None; // jump table or indirect tail call
            }
            target_clobbers(ops, lookup)
        }
        "ret" | "retq" => Some(0),
        _ if mnem.starts_with('j') => {
            // Conditional branch: a local label, or a conditional tail call.
            if ops.starts_with('*') {
                return None;
            }
            target_clobbers(ops, lookup)
        }
        _ => {
            // For destination-only instructions, only the destination
            // register is a write — source operands are reads. This is more
            // precise than the conservative all-mentioned mask and lets the
            // keep analysis retain source registers across calls (GCC's
            // `-fipa-ra` behavior). The implicit-write table is still
            // consulted for instructions that have implicit GP writes
            // (`div`, `mul`, `cpuid`, …).
            if let Some(dest_fam) = dest_only_family(mnem, ops) {
                return Some(dest_fam | implicit_writes(mnem, ops)?);
            }
            Some(named | implicit_writes(mnem, ops)?)
        }
    }
}

/// `true` for a `.section` operand list naming executable code.
fn section_is_text(args: &str) -> bool {
    let name = args.split(',').next().unwrap_or("").trim();
    name.starts_with(".text") || args.split(',').nth(1).is_some_and(|f| f.contains('x'))
}

/// Caller-saved GP families the function text `text` may write (including
/// through the functions it calls), or `None` when the text contains
/// anything the scanner does not classify exactly. `lookup` answers the
/// summary of a called symbol.
pub(crate) fn text_clobbers(text: &str, lookup: &dyn Fn(&str) -> Option<u16>) -> Option<u16> {
    let mut acc = 0u16;
    let mut in_text = true;
    for raw in text.lines() {
        // Comments (the LCCC_* markers among them) carry no instructions.
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.ends_with(':') && !line.contains(char::is_whitespace) {
            continue; // label
        }
        if let Some(dir) = line.strip_prefix('.') {
            let (d, args) = dir.split_once(char::is_whitespace).unwrap_or((dir, ""));
            match d {
                "text" => in_text = true,
                "data" | "bss" => in_text = false,
                "section" => in_text = section_is_text(args),
                "pushsection" | "popsection" | "previous" | "subsection" => return None,
                "byte" | "short" | "value" | "word" | "long" | "int" | "quad" | "2byte"
                | "4byte" | "8byte" | "octa" | "inst" | "ascii" | "asciz" | "string" | "zero"
                | "skip" | "space" | "fill" | "incbin"
                    if in_text =>
                {
                    return None;
                }
                _ => {}
            }
            continue;
        }
        if !in_text {
            continue;
        }
        for insn in line.split(';') {
            if !insn.trim().is_empty() {
                acc |= insn_writes(insn, lookup)?;
            }
        }
    }
    Some(acc & SYSV_CALLER_SAVED)
}

/// Functions whose IPA-RA assumptions the final text violates.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct IpaViolations {
    /// Summarized functions whose final text clobbers more than predicted.
    pub(crate) callees: Vec<String>,
    /// Callers whose final text calls something its record does not cover.
    pub(crate) callers: Vec<String>,
}

impl IpaViolations {
    pub(crate) fn is_empty(&self) -> bool {
        self.callees.is_empty() && self.callers.is_empty()
    }
}

/// The body lines of `name` in the final assembly: from the `name:` label to
/// its `.size name, ...` directive.
fn function_body<'a>(
    lines: &'a [&'a str],
    index: &FxHashMap<&str, usize>,
    name: &str,
) -> Option<&'a [&'a str]> {
    let start = *index.get(name)?;
    let size = format!(".size {name},");
    let end = lines[start..]
        .iter()
        .position(|l| l.trim_start().starts_with(&size))?;
    Some(&lines[start + 1..start + end])
}

/// Re-derive every summary from the final assembly `asm` and re-check every
/// caller record against it (contract step 4).
pub(crate) fn verify(asm: &str, state: &IpaRaState) -> IpaViolations {
    let mut out = IpaViolations::default();
    if state.records.is_empty() {
        return out;
    }
    let lines: Vec<&str> = asm.lines().collect();
    let mut index: FxHashMap<&str, usize> = FxHashMap::default();
    // A name defined twice makes `function_body` ambiguous: a summary could
    // be derived from the wrong definition and the keep-set proof built on
    // it would be unverifiable. Such names fail closed (every record naming
    // them is a violation) instead of picking a definition.
    let mut duplicated: FxHashSet<&str> = FxHashSet::default();
    for (i, l) in lines.iter().enumerate() {
        if let Some(label) = l.strip_suffix(':') {
            if !label.contains(char::is_whitespace) && !label.starts_with('.') {
                if index.insert(label, i).is_some() {
                    duplicated.insert(label);
                }
            }
        }
    }
    // Final summaries in emission order: every callee a summary depends on
    // was summarized (and is re-derived here) before it.
    let mut actual: FxHashMap<&str, u16> = FxHashMap::default();
    for name in &state.order {
        let predicted = state.summaries[name];
        let final_mask = (if duplicated.contains(name.as_str()) {
            None
        } else {
            function_body(&lines, &index, name)
        })
        .and_then(|body| text_clobbers(&body.join("\n"), &|s| actual.get(s).copied()));
        // Only growth in a keep candidate can falsify a keep set: every
        // keep set is a subset of `KEEP_CANDIDATES` (`keep_set`), and the
        // caller check below tests the FINAL mask against it exactly. Growth
        // elsewhere — the late peephole moving a saved value into `%r11`
        // (`callee_saves::rename_saved_values_into_free_scratch`) — is
        // recorded in `actual` and composes into the callers' masks.
        match final_mask {
            Some(m) if m & !predicted & KEEP_CANDIDATES == 0 => {
                actual.insert(name.as_str(), m);
            }
            _ => out.callees.push(name.clone()),
        }
    }
    let mut callers: Vec<&String> = state.records.keys().collect();
    callers.sort();
    for caller in callers {
        let (keep, callees) = &state.records[caller];
        let calls_ok = function_body(&lines, &index, caller).is_some_and(|body| {
            body.iter().all(|l| {
                let line = l.split('#').next().unwrap_or("").trim();
                let Some(ops) = line
                    .strip_prefix("call ")
                    .or_else(|| line.strip_prefix("callq "))
                else {
                    return true;
                };
                let ops = ops.trim();
                if ops.starts_with('.') || ops == "__stack_chk_fail" {
                    return true;
                }
                if ops.starts_with('*') {
                    // TLSDESC preserves all but %rax, which no keep set holds.
                    return ops.contains("@TLSCALL(%rax)");
                }
                let sym = ops.strip_suffix("@PLT").unwrap_or(ops);
                // A twice-defined target has no trustworthy summary.
                !duplicated.contains(sym)
                    && callees.iter().any(|c| c == sym)
                    && actual.get(sym).is_some_and(|m| m & keep == 0)
            })
        });
        if !calls_ok {
            out.callers.push(caller.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callee_first_order_is_stable_and_transitive() {
        // 0 calls 1, 1 calls 2; an unrelated fourth node keeps source order.
        let order = callee_first_order(&[vec![1], vec![2], vec![], vec![]]);
        assert_eq!(order, vec![2, 1, 0, 3]);
    }

    #[test]
    fn recursive_components_terminate_without_duplicate_emission() {
        let order = callee_first_order(&[vec![1], vec![0], vec![1]]);
        assert_eq!(order.len(), 3);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2]);
    }

    fn none(_: &str) -> Option<u16> {
        None
    }

    #[test]
    fn helper_body_clobbers_exactly_what_it_names() {
        let helper = "helper:\n.cfi_startproc\n    # LCCC_RET_RAX 1\n    xorq salt(%rip), %rdi\n\
                      \x20   movabsq $-2960836687051489901, %rax\n    imulq %rax, %rdi\n\
                      \x20   movq %rdi, %rax\n    ret\n.cfi_endproc\n";
        assert_eq!(text_clobbers(helper, &none), Some(RAX | RDI));
    }

    /// The `v`/`p` clean table is fail-closed: a mnemonic outside it (a
    /// future SIMD extension, a renamed system instruction) refuses the
    /// summary instead of being assumed clean; tabled families and the
    /// x87 exception stay classified.
    #[test]
    fn simd_table_is_fail_closed() {
        // Tabled families: known-clean.
        for m in [
            "vpmovmskb",
            "vpmaxsd",
            "vunpckhpd",
            "vfmadd231pd",
            "vblendvpd",
            "vzeroupper",
            "pshufd",
            "popcnt",
            "pxor",
            "faddp",
            "fstps",
        ] {
            assert_eq!(implicit_writes(m, " %r10, %xmm0"), Some(0), "{m}");
        }
        // No-operand fnstsw still hits the explicit AX arm.
        assert_eq!(implicit_writes("fnstsw", ""), Some(RAX));
        // Outside the table: unclassified, summary refused.
        for m in [
            "vfoo",
            "vmyfutureext",
            "pvxyz",
            "vmcall",
            "pconfig",
            "vmlaunch",
        ] {
            assert_eq!(implicit_writes(m, " %r10, %xmm0"), None, "{m}");
        }
    }

    #[test]
    fn implicit_writers_are_counted() {
        let cases: &[(&str, u16)] = &[
            ("    cqto\n    idivq %rcx\n", RAX | RCX | RDX),
            ("    rep movsb\n", RAX | RCX | RSI | RDI),
            ("    rep stosq\n", RAX | RCX | RSI | RDI),
            ("    cltq\n", RAX),
            ("    mulq %r8\n", RAX | RDX | R8),
            // `imul` 2-operand form writes only its destination.
            ("    imulq %r8, %r9\n", R9),
            ("    imulq %r8\n", RAX | RDX | R8),
            ("    lock cmpxchgq %rcx, (%r8)\n", RAX | RCX | R8),
            ("    cmpxchg16b (%rdi)\n", RAX | RDX | RDI),
            ("    cpuid\n", RAX | RCX | RDX),
            ("    rdtscp\n", RAX | RCX | RDX),
            ("    syscall\n", RAX | RCX | R11),
            ("    pcmpistri $12, %xmm1, %xmm0\n", RCX),
            // Destination-only census classes: the source mentions are
            // reads, the destination the only write (`movsbl`'s size-
            // stripped stem `movsb` is guarded by its comma from the
            // operand-less string move).
            ("    movsbl %r9b, %r10d\n", R10),
            ("    movsd %xmm0, 8(%rsi)\n", RSI),
            ("    vmovdqu (%r8), %ymm0\n    vzeroupper\n", R8),
            ("    sete %sil\n    movzbl %sil, %esi\n", RSI),
            ("    nop;nop;nop\n", 0),
        ];
        for (text, want) in cases {
            assert_eq!(text_clobbers(text, &none), Some(*want), "{text}");
        }
        // Callee-saved writes are the callee's own obligation: push/pop
        // of %rbx write no caller-saved register, and `movq %rdi, %rbx`
        // writes only its destination (%rbx, callee-saved) — %rdi is a
        // read, not a write.
        assert_eq!(
            text_clobbers(
                "    pushq %rbx\n    movq %rdi, %rbx\n    popq %rbx\n",
                &none
            ),
            Some(0)
        );
    }

    #[test]
    fn destination_only_census_classes_write_only_their_destination() {
        let none = |_s: &str| None;
        // Every destination-writing class the emitted-text census shows,
        // with the false clobber the all-mentioned mask would have added:
        // the extended moves (209 movzbl + 86 movslq + 56 movsbq + 47
        // movzwl + 28 movsbl + 14 movswq + 10 movzbq + 8 movswl per
        // corpus), movabs, the rotates, the bit scans/encodings, the BMI
        // destination-last forms, shld/shrd, cmovCC and bt. A false
        // clobber of a keep candidate (%r8-%r11, %rsi, %rdi) costs a
        // keepable register for every call to such a callee.
        let cases: &[(&str, u16)] = &[
            ("    movabsq $0x7fffffffffffffff, %rax\n", RAX),
            // Destinations OUTSIDE SYSV_CALLER_SAVED are masked by
            // text_clobbers (a callee-saved write is the callee's own
            // obligation), so a precision win onto %rbx shows as 0: the
            // all-mentioned mask would still report RAX here.
            ("    movzbl %al, %ebx\n", 0),
            // A zero-extend through memory only reads its base: %r11
            // stays keepable (the all-mentioned mask clobbered it).
            ("    movzbl (%r11), %esi\n", RSI),
            ("    movzwl %ax, %r10d\n", R10),
            ("    movzbq %r8b, %r9\n", R9),
            ("    movslq %edi, %r8\n", R8),
            ("    movsbq %al, %r9\n", R9),
            ("    movswl %ax, %r11d\n", R11),
            ("    movswq %r8w, %r9\n", R9),
            ("    movzx %al, %edx\n", RDX),
            ("    movsxd %r8d, %r9\n", R9),
            // Rotates and the `sal` spelling.
            ("    rolq %r8\n", R8),
            ("    rorl $7, %r9d\n", R9),
            ("    salq $3, %r10\n", R10),
            ("    rorxq $9, %r8, %r9\n", R9),
            // Bit scans and encodings: bsf/bsr's destination is
            // undefined for a zero source, but it is still the only GP
            // register written.
            ("    bsrl %eax, %ebx\n", 0),
            ("    bsfq (%r11), %r10\n", R10),
            ("    popcntq %r8, %r9\n", R9),
            ("    tzcntl %eax, %r11d\n", R11),
            ("    lzcntq %r8, %r9\n", R9),
            ("    crc32q (%r8), %rax\n", RAX),
            // BMI1/BMI2 destination-last three-operand forms.
            ("    andnl %r8d, %r9d, %r10d\n", R10),
            ("    bextrl %r8d, %r9d, %r10d\n", R10),
            ("    bzhil %r8d, %r9d, %r10d\n", R10),
            ("    pdepq %r8, %r9, %r10\n", R10),
            ("    pextq %r8, %r9, %r10\n", R10),
            ("    shlxq %rcx, %r8, %r9\n", R9),
            ("    sarxl %r8d, %r9d, %r10d\n", R10),
            ("    blsrl %eax, %ebx\n", 0),
            // Double shifts: the third (last) operand is the destination
            // (masked to 0 through the callee-saved %rbx; the all-mentioned
            // mask would report RAX).
            ("    shldq %cl, %rax, %rbx\n", 0),
            ("    shrdq $4, %r8, %r9\n", R9),
            // setCC/cmovCC: every condition spelling, including the
            // alternates (`setb`, `setnp`) and condition+size suffixes
            // (`cmovneq`, `cmovgel`).
            ("    sete %al\n", RAX),
            ("    setb %r8b\n", R8),
            ("    setnp %r11b\n", R11),
            ("    setg %r10b\n", R10),
            ("    cmovneq %r10, %r11\n", R11),
            ("    cmovnel %r8d, %r9d\n", R9),
            ("    cmovgeq %rax, %rbx\n", 0),
            // `bt` writes nothing: both operands are reads.
            ("    btl %eax, (%r11)\n", 0),
            ("    btl $3, %r10\n", 0),
            // Memory-destination forms of writing classes: no GP write
            // (the base register is a read the all-mentioned mask used
            // to count as a clobber).
            ("    btsq %rax, (%r11)\n", 0),
            ("    shlq %cl, 8(%r10)\n", 0),
        ];
        for (text, want) in cases {
            assert_eq!(text_clobbers(text, &none), Some(*want), "{text}");
        }
    }

    #[test]
    fn conservative_fallback_survives_for_two_destination_forms() {
        let none = |_s: &str| None;
        // Classes that must stay on the all-mentioned path: `mulx`
        // writes BOTH named destinations (and reads %rdx), `xadd`
        // writes both operands, and the operand-less string moves keep
        // their implicit RSI/RDI writes (`movsb` is the size-stripped
        // stem of `movsbl` — the comma separates the two spellings).
        let cases: &[(&str, u16)] = &[
            ("    mulxq %r8, %r9, %r10\n", R8 | R9 | R10),
            ("    xaddl %eax, (%r11)\n", RAX | R11),
            ("    xaddq %r8, %r9\n", R8 | R9),
            ("    movsb\n", RAX | RCX | RSI | RDI),
            ("    movsq\n", RAX | RCX | RSI | RDI),
            ("    rep movsw\n", RAX | RCX | RSI | RDI),
        ];
        for (text, want) in cases {
            assert_eq!(text_clobbers(text, &none), Some(*want), "{text}");
        }
    }

    #[test]
    fn unclassified_text_has_no_summary() {
        for text in [
            "    call printf\n",
            "    call *%rax\n",
            "    jmp *%rcx\n",
            "    jmp other\n",
            "    rdmsr\n",
            "    vmcall\n",
            "    int $128\n",
            "    loop .L1\n",
            "    movq %cr3, %rax\n",
            ".pushsection .data\n.popsection\n",
            "    .byte 0x0f, 0x0b\n",
            "    movq %r99, %rax\n",
        ] {
            assert_eq!(text_clobbers(text, &none), None, "{text}");
        }
    }

    /// A callee that returns through `__x86_return_thunk` is summarised like
    /// its `ret` twin: the thunk is the return and owns no register.  Any
    /// other symbol the text jumps to still has to have a summary.
    #[test]
    fn a_return_through_the_thunk_clobbers_what_a_ret_does() {
        let body = "    leal 1(%rdi, %rdi, 2), %eax\n";
        let plain = text_clobbers(&format!("{body}    ret\n"), &none);
        // `leal` writes only its destination; the source mentions are reads.
        assert_eq!(plain, Some(RAX));
        assert_eq!(
            text_clobbers(&format!("{body}    jmp __x86_return_thunk\n"), &none),
            plain
        );
        for unknown in [
            "    jmp __x86_return_thunk_ecx\n",
            "    jmp __x86_return_thunk@PLT\n",
            "    jne __x86_return_thunk\n",
            "    call __x86_return_thunk\n",
            "    jmp elsewhere\n",
        ] {
            assert_eq!(
                text_clobbers(&format!("{body}{unknown}"), &none),
                None,
                "{unknown}"
            );
        }
    }

    #[test]
    fn calls_compose_summaries() {
        let lookup = |s: &str| (s == "leaf").then_some(RAX | R8);
        assert_eq!(
            text_clobbers("    call leaf\n    ret\n", &lookup),
            Some(RAX | R8)
        );
        assert_eq!(
            text_clobbers("    call leaf@PLT\n", &lookup),
            Some(RAX | R8)
        );
        assert_eq!(text_clobbers("    jmp leaf\n", &lookup), Some(RAX | R8));
        assert_eq!(text_clobbers("    jne leaf\n", &lookup), Some(RAX | R8));
        assert_eq!(text_clobbers("    call .Lrpl_set\n", &lookup), Some(0));
        assert_eq!(
            text_clobbers("    call __stack_chk_fail\n", &lookup),
            Some(0)
        );
        assert_eq!(
            text_clobbers(
                "    leaq x@TLSDESC(%rip), %rax\n    call *x@TLSCALL(%rax)\n",
                &lookup
            ),
            Some(RAX)
        );
    }

    #[test]
    fn data_sections_are_skipped_and_text_bytes_refused() {
        let jt =
            "    movq %rdi, %r8\n.section .rodata\n.LJT:\n    .long .L1-.LJT\n.text\n    ret\n";
        // `mov` writes only its destination; the source mention is a read.
        assert_eq!(text_clobbers(jt, &none), Some(R8));
        assert_eq!(
            text_clobbers(".section .text.hot,\"ax\",@progbits\n    .byte 1\n", &none),
            None
        );
    }

    fn info(types: &[IrType], ret: IrType) -> CallInfo {
        CallInfo {
            args: types
                .iter()
                .map(|_| {
                    crate::ir::reexports::Operand::Const(crate::ir::reexports::IrConst::I64(0))
                })
                .collect(),
            arg_types: types.to_vec(),
            return_type: ret,
            struct_arg_sizes: vec![None; types.len()],
            ..CallInfo::default()
        }
    }

    #[test]
    fn call_shape_and_staging() {
        assert_eq!(call_staging(&info(&[IrType::I64], IrType::I64)), Some(RDI));
        assert_eq!(
            call_staging(&info(
                &[IrType::Ptr, IrType::F64, IrType::U32],
                IrType::Void
            )),
            Some(RDI | RSI)
        );
        let six = [IrType::I64; 6];
        assert_eq!(
            call_staging(&info(&six, IrType::F32)),
            Some(RDI | RSI | RDX | RCX | R8 | R9)
        );
        assert_eq!(
            call_staging(&info(&[IrType::I64; 7], IrType::I64)),
            None,
            "stack argument"
        );
        assert_eq!(call_staging(&info(&[IrType::I128], IrType::I64)), None);
        assert_eq!(call_staging(&info(&[IrType::F128], IrType::I64)), None);
        assert_eq!(call_staging(&info(&[IrType::I64], IrType::I128)), None);
        let mut v = info(&[IrType::I64], IrType::I64);
        v.is_variadic = true;
        assert_eq!(call_staging(&v), None);
        let mut s = info(&[IrType::Ptr], IrType::Void);
        s.struct_arg_sizes = vec![Some(24)];
        assert_eq!(call_staging(&s), None);
    }

    /// Every route by which a symbol's link-time binding escapes its
    /// `IrFunction` makes it opaque; a local visibility does not.
    #[test]
    fn opaque_symbols_cover_every_out_of_function_binding() {
        let mut m = IrModule::new();
        m.symbol_attrs.push(("pw".into(), true, None));
        m.symbol_attrs
            .push(("hid".into(), false, Some("hidden".into())));
        m.symbol_attrs
            .push(("prot".into(), false, Some("protected".into())));
        m.symbol_attrs
            .push(("dflt".into(), false, Some("default".into())));
        m.toplevel_asm.push(".weak ta\n.set alias_x, other".into());
        m.toplevel_asm.push("\t.weak\tasm_cname".into());
        m.asm_labels.insert("cname".into(), "asm_cname".into());
        m.asm_labels.insert("quiet".into(), "asm_quiet".into());
        let o = module_opaque_symbols(&m);
        for s in ["pw", "dflt", "ta", "alias_x", "other", "asm_cname", "cname"] {
            assert!(o.contains(s), "{s} must be opaque: {o:?}");
        }
        for s in ["hid", "prot", "quiet", "asm_quiet"] {
            assert!(!o.contains(s), "{s} must stay summarizable: {o:?}");
        }
    }

    #[test]
    fn opaque_symbol_is_never_summarized() {
        let f = IrFunction::new("leaf".into(), IrType::I64, Vec::new(), false);
        let text = "leaf:\n    movq %rdi, %rax\n    ret\n";
        let mut st = IpaRaState::new(true, FxHashSet::default(), FxHashSet::default(), false);
        st.note_function_emitted(&f, true, text);
        assert!(st.summaries.contains_key("leaf"), "control must summarize");
        let mut st = IpaRaState::new(true, FxHashSet::default(), FxHashSet::default(), false)
            .with_opaque_symbols(std::iter::once("leaf".to_string()).collect());
        st.note_function_emitted(&f, true, text);
        assert_eq!(st.summaries.get("leaf"), None);
    }

    #[test]
    fn verify_accepts_exact_and_rejects_grown_or_uncovered() {
        let mut st = IpaRaState::new(true, FxHashSet::default(), FxHashSet::default(), false);
        st.summaries.insert("helper".into(), RAX | RDI);
        st.order.push("helper".into());
        st.record("main", R8 | R9 | RSI, vec!["helper".into()]);
        let good = "helper:\n    movq %rdi, %rax\n    ret\n.size helper, .-helper\n\
                    main:\n    call helper\n    # LCCC_IPA_KEEP 0x0340\n    ret\n.size main, .-main\n";
        assert!(verify(good, &st).is_empty());
        // The peephole introduced an %r8 write into the callee.
        let grown = good.replace(
            "    movq %rdi, %rax\n",
            "    movq %rdi, %r8\n    movq %r8, %rax\n",
        );
        assert_eq!(verify(&grown, &st).callees, vec!["helper".to_string()]);
        assert_eq!(verify(&grown, &st).callers, vec!["main".to_string()]);
        // Growth outside the keep candidates (a saved value moved into
        // %rcx by the late peephole) falsifies no keep set.
        let scratch = good.replace(
            "    movq %rdi, %rax\n",
            "    movq %rdi, %rcx\n    movq %rcx, %rax\n",
        );
        assert!(verify(&scratch, &st).is_empty());
        // ...but it still composes: a caller keeping %r11 would be caught
        // by the exact caller check (here a record that keeps it).
        let r11_scratch = good.replace(
            "    movq %rdi, %rax\n",
            "    movq %rdi, %r11\n    movq %r11, %rax\n",
        );
        let mut st11 = IpaRaState::new(true, FxHashSet::default(), FxHashSet::default(), false);
        st11.summaries.insert("helper".into(), RAX | RDI);
        st11.order.push("helper".into());
        st11.record("main", R11, vec!["helper".into()]);
        assert_eq!(
            verify(&r11_scratch, &st11).callers,
            vec!["main".to_string()]
        );
        // A call the record does not cover (a late libcall).
        let extra = good.replace(
            "    ret\n.size main",
            "    call memcpy\n    ret\n.size main",
        );
        let v = verify(&extra, &st);
        assert!(v.callees.is_empty());
        assert_eq!(v.callers, vec!["main".to_string()]);
        // A missing body is a violation, never an assumption.
        assert_eq!(
            verify("main:\n    ret\n.size main, .-main\n", &st).callees,
            vec!["helper".to_string()]
        );
    }

    /// A function that calls `callee` (restricted shape) and returns.
    fn call_func(name: &str) -> IrFunction {
        use crate::ir::reexports::{BasicBlock, BlockId, Terminator};
        let mut f = IrFunction::new(name.into(), IrType::I64, vec![], false);
        f.blocks = vec![BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::Call {
                func: "callee".into(),
                info: info(&[], IrType::I64),
            }],
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        }];
        f.next_value_id = 1;
        f
    }

    /// One pass, no fixpoint: summarization is emission-order dependent, and
    /// the degradation is silent by design. Callee-first, both functions are
    /// summarized. Caller-first, the caller is self-limiting (no summary and
    /// no keep set, `keep_set` being fail-closed on a missing callee
    /// summary) while the callee still is. Because no IPA-RA assumption was
    /// ever recorded for the self-limiting caller, `verify` reports nothing
    /// in either order: ordering changes which optimizations are realized,
    /// never correctness.
    #[test]
    fn one_pass_summary_order_self_limits() {
        let callee = call_func("callee");
        let caller = call_func("caller");
        let callee_text = "callee:\n    ret\n.size callee, .-callee\n";
        let caller_text = "caller:\n    call callee\n    ret\n.size caller, .-caller\n";
        let full = format!("{callee_text}{caller_text}");

        // Callee emitted first: both summarized, in order.
        let mut st = IpaRaState::new(true, FxHashSet::default(), FxHashSet::default(), false);
        st.note_function_emitted(&callee, true, callee_text);
        st.note_function_emitted(&caller, true, caller_text);
        assert_eq!(st.order, vec!["callee".to_string(), "caller".to_string()]);
        assert!(verify(&full, &st).is_empty());

        // Caller emitted first: the caller stays un-summarized even after
        // the callee appears; its keep set is denied; verify stays clean.
        let mut st = IpaRaState::new(true, FxHashSet::default(), FxHashSet::default(), false);
        st.note_function_emitted(&caller, true, caller_text);
        assert!(!st.summaries.contains_key("caller"));
        assert_eq!(st.keep_set(&caller, KEEP_CANDIDATES).0, 0);
        st.note_function_emitted(&callee, true, callee_text);
        assert!(st.summaries.contains_key("callee"));
        assert_eq!(st.order, vec!["callee".to_string()]);
        assert!(verify(&full, &st).is_empty());
    }

    /// The driver's poison->regenerate contract: a callee whose summary a
    /// previous `verify` rejected is never re-summarized, a caller whose
    /// keep set was rejected never gets one, and the disabled state (round
    /// budget exhausted) carries no records, so the final regeneration
    /// always converges with `verify` clean.
    #[test]
    fn poison_contract_drives_regeneration() {
        let callees: FxHashSet<String> = ["callee".into()].into_iter().collect();
        let callers: FxHashSet<String> = ["main".into()].into_iter().collect();
        let mut st = IpaRaState::new(true, callees, callers, false);
        let f = call_func("callee");
        st.note_function_emitted(&f, true, "callee:\n    ret\n.size callee, .-callee\n");
        assert!(
            st.summaries.is_empty(),
            "poisoned callee must not be summarized"
        );
        let m = call_func("main");
        assert_eq!(st.keep_set(&m, KEEP_CANDIDATES), (0, Vec::new()));
        let off = IpaRaState::new(false, FxHashSet::default(), FxHashSet::default(), false);
        assert!(verify("main:\n    ret\n.size main, .-main\n", &off).is_empty());
    }

    /// The trace's missing-callee scan must name exactly the symbols a
    /// skipped summarization blocked on: external, non-`__stack_chk_fail`,
    /// not local labels or `*`-indirect, and not yet summarized.
    #[test]
    fn missing_callee_scan_names_only_unsummarized_external() {
        let mut summaries: FxHashMap<String, u16> = FxHashMap::default();
        summaries.insert("known".into(), 0);
        let text = "f:\n    call known\n    call missing@PLT\n    call .LBB2\n    call *%rax\n    \
                    call __stack_chk_fail\n    call other\n";
        let mut got = missing_callee_summaries(text, &summaries);
        got.sort();
        assert_eq!(got, vec!["missing".to_string(), "other".to_string()]);
    }

    /// The full binds-locally matrix. A wrong `true` is a correctness hole
    /// (the summary would describe text the call never executes), so every
    /// row is pinned: internal linkage and the non-interposable
    /// visibilities bind locally everywhere; default-visibility globals do
    /// in non-PIC output and in PIE executables (the executable heads its
    /// own dynamic scope, ahead of LD_PRELOAD), never in a DSO, and a
    /// PIC-nor-PIE-nor-DSO relocatable is refused.
    #[test]
    fn binds_locally_matrix() {
        // (is_static, visibility, pic, pie, shared_lib) -> expected
        let cases: &[(bool, Option<&str>, bool, bool, bool, bool)] = &[
            // internal linkage: always local, in every context.
            (true, None, false, false, false, true),
            (true, Some("default"), true, true, true, true),
            (true, Some("hidden"), true, false, true, true),
            // non-interposable visibility: always local.
            (false, Some("hidden"), true, false, true, true),
            (false, Some("internal"), true, false, true, true),
            (false, Some("protected"), true, false, true, true),
            (false, Some("hidden"), false, false, false, true),
            (false, Some("protected"), true, true, true, true),
            (false, Some("internal"), true, true, false, true),
            // default visibility, non-PIC: static link resolution.
            (false, None, false, false, false, true),
            (false, Some("default"), false, false, true, true),
            // default visibility, PIE executable: the executable's own
            // definitions head its dynamic scope and are never preempted.
            (false, None, true, true, false, true),
            (false, Some("default"), true, true, false, true),
            // default visibility, DSO: interposable at load time.
            (false, None, true, false, true, false),
            (false, None, true, true, true, false),
            (false, Some("default"), true, false, true, false),
            // default visibility, PIC but neither PIE nor DSO: the final
            // link is unknown, so assume interposable.
            (false, None, true, false, false, false),
            (false, Some("default"), true, false, false, false),
        ];
        for &(s, v, pic, pie, shared, want) in cases {
            assert_eq!(
                call_binds_locally(s, v, pic, pie, shared),
                want,
                "static={s} vis={v:?} pic={pic} pie={pie} shared={shared}"
            );
        }
    }

    /// A twice-defined name is ambiguous, not first-wins: whichever body
    /// `function_body` would pick, the summary cannot be trusted, so both
    /// the callee summary and every caller record naming it fail closed.
    #[test]
    fn verify_fails_closed_on_duplicated_label() {
        let mut st = IpaRaState::new(true, FxHashSet::default(), FxHashSet::default(), false);
        // `movq %rdi, %rax` names both families, so the predicted summary
        // carries both.
        st.summaries.insert("helper".into(), RAX | RDI);
        st.order.push("helper".into());
        st.record("main", R8 | R9, vec!["helper".into()]);
        // Both definitions are individually clean against the predicted
        // summary: a first-wins index would hide the second one and let the
        // verification pass.
        let dup = "helper:\n    movq %rdi, %rax\n    ret\n.size helper, .-helper\n\
                   helper:\n    xorq %r9, %r9\n    ret\n.size helper, .-helper\n\
                   main:\n    call helper\n    ret\n.size main, .-main\n";
        let v = verify(dup, &st);
        assert_eq!(v.callees, vec!["helper".to_string()]);
        assert_eq!(v.callers, vec!["main".to_string()]);
        // One definition: clean.
        let single = "helper:\n    movq %rdi, %rax\n    ret\n.size helper, .-helper\n\
              main:\n    call helper\n    ret\n.size main, .-main\n";
        assert!(verify(single, &st).is_empty());
    }
}
