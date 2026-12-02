//! Loop-carried store-to-load forwarding (distance-1 predictive commoning).
//!
//! Recurrence loops of the form
//!
//! ```c
//! for (i = lo; i <= hi; i++) {
//!     a[i] = a[i - 1] + p;          // prefix sums, IIR filters, DP tables,
//!     ...                           // Adler rolling sums, LCG tables, ...
//! }
//! ```
//!
//! store `a[i]` in iteration n and load `a[i-1]` in iteration n+1 through the
//! **same address**. Without this pass the load is a store-to-load-forwarding
//! round trip through the L1D (≈5 cycles on Raptor Lake, on the loop's
//! critical path); GCC keeps the value in a register (`tree-predcom`,
//! distance 1) and the loop runs at 1 cycle/iteration. lccc measured 2.19×
//! slower than GCC on `tls_seg_access` for exactly this reason.
//!
//! The pass turns the load into a header phi:
//!
//! ```text
//! preheader:  q0 = load  addr_L(0)            // first iteration's value
//! header:     q  = phi(q0 [preheader], v [latch])
//! body:       store v -> addr_S(n)            // unchanged
//!             (load addr_L(n) deleted; all uses renamed to q)
//! ```
//!
//! # Address model
//!
//! Every pointer expression that reaches a loop load/store is normalised to
//! an affine chain of recurrences over the loop's iteration number `n`:
//!
//! ```text
//! addr(n) = root + Σ c_k·inv_k + stride·n + base
//! ```
//!
//! where `root` is a loop-invariant pointer (`GlobalAddr`, `Alloca`, or an
//! opaque invariant pointer), `inv_k` are loop-invariant pointer-width
//! integers, and `stride`/`base` are compile-time constants. Header phis with
//! a constant step (`i = phi(init, i + c)`, marching pointers
//! `p = phi(p0, p + 8)`), `GetElementPtr`, `Add`/`Sub`/`Shl`/`Mul` by
//! constants, `Copy` and same-width `Cast` are folded; everything else is
//! opaque and fails the candidate closed. Only pointer-width integer
//! arithmetic is modelled, so wrapping narrow induction variables can never
//! be mistaken for linear addresses (`iv_widen` runs first and widens the
//! common `int i` shapes).
//!
//! # Legality (all required; every check fails closed)
//!
//! 1. Natural loop with a unique preheader and a single latch.
//! 2. `S` (store) and `L` (load) are non-volatile, default address space,
//!    identical `IrType`, `S` dominates the latch (executes every iteration).
//! 3. `lin(L.ptr)` and `lin(S.ptr)` have the same root object, identical
//!    invariant terms, identical non-zero stride `a` with `|a| ≥ size`, and
//!    `base_S = base_L + a` — i.e. `addr_L(n+1) == addr_S(n)` and the two
//!    accesses in the same iteration never overlap.
//! 4. No instruction in the loop has unmodelled memory effects (calls,
//!    memcpy, intrinsics, atomics, inline asm, va_*, stack ops ...).
//! 5. Every other store `T` in the loop is provably disjoint from `L` for
//!    all iteration pairs: distinct object roots (two different globals, two
//!    different allocas, or global vs alloca), or the same root with the
//!    same stride and invariant terms whose byte window
//!    `(base_T - base_L) mod |a|` never intersects `L`'s window
//!    (interleaved struct fields). Anything else — unknown roots, different
//!    strides — rejects the candidate.
//! 6. The preheader load `addr_L(0)` must be safe to execute even when the
//!    loop body would not run: either the root is a `GlobalAddr`/`Alloca`
//!    of known size with no invariant terms and `[base_L, base_L+size)`
//!    inside the object, or `L`'s block dominates the latch **and** every
//!    exiting block (so `L` executes before any exit whenever the loop is
//!    entered at all).
//! 7. The loop's header does not already carry more than
//!    `MAX_CARRIED_PHIS` values (register-pressure guard; one saved load is
//!    not worth a spill).
//!
//! # Soundness argument
//!
//! Let `M(x)` be the memory at address `x`. `q_0 = M(addr_L(0))` at the
//! preheader; by (5) and (3) no store between the preheader and `L` in
//! iteration 0 touches `addr_L(0)` (`S(0)` writes `addr_L(0)+a`, disjoint by
//! `|a| ≥ size`), so `q_0 == L_0`. For n ≥ 0, `S(n)` writes `v_n` to
//! `addr_S(n) = addr_L(n+1)`; between `S(n)` and `L(n+1)` the only stores are
//! later stores of iteration n and earlier stores of iteration n+1, all of
//! which are either `S` at a different iteration (distinct address, `a ≠ 0`,
//! `|a| ≥ size`) or provably disjoint `T`s (5). Hence `L_{n+1} == v_n ==
//! q_{n+1}`. `q` is defined in the header, which dominates every use of `L`,
//! so renaming is semantics-preserving. The store itself is kept: memory
//! stays observable.
//!
//! Kill switch: `CCC_NO_LOOP_CARRIED_FWD=1`.
//! Explainability: `CCC_DEBUG_LOOP_CARRIED_FWD=1` prints applied rewrites and
//! every rejected (load, store) pair that matched the address shape.

use super::loop_analysis::{self, DominanceChecker, NaturalLoop};
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::source::Span;
use crate::common::types::{AddressSpace, IrType, target_ptr_size};
use crate::ir::analysis::CfgAnalysis;
use crate::ir::reexports::{
    BlockId, Instruction, IrBinOp, IrConst, IrFunction, IrModule, Operand, Value,
};
use crate::passes::round_cap;

/// Loop-carried phi budget per header (GPR-class). Beyond this the scan
/// allocator is already at its limit on x86-64 (14 allocatable GPRs minus
/// scratch); adding a carried value costs a spill that outweighs one load.
const MAX_CARRIED_PHIS: usize = 10;
/// Recursion fuel for the affine address normaliser.
const LIN_FUEL: u32 = 24;
/// Upper bound on rewrites per function per round (compile-time guard).
const MAX_REWRITES: usize = 64;
/// Fixpoint rounds: a rewrite can expose a chained recurrence
/// (`a[i] = a[i-1] + a[i-2]` needs two rounds).
const MAX_ROUNDS: usize = 3;
/// Cap on load-to-load sliding-window predictive commoning phis added to a
/// single loop, keeping register pressure bounded on wide stencils.
const MAX_LOAD_FWD_PER_LOOP: usize = 4;

#[derive(Clone, Copy)]
struct Env {
    disabled: bool,
    debug: bool,
    load_predcom: bool,
}

impl Env {
    fn read() -> Self {
        Self {
            disabled: std::env::var_os("CCC_NO_LOOP_CARRIED_FWD").is_some(),
            debug: std::env::var_os("CCC_DEBUG_LOOP_CARRIED_FWD").is_some(),
            load_predcom: false,
        }
    }
}

/// Identity of the object a normalised address points into.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Root {
    Global(String),
    Alloca(u32),
    /// Loop-invariant pointer of unknown provenance (parameter, loaded
    /// pointer, ...). Two `Opaque` roots are the same object iff they are
    /// the same SSA value; an `Opaque` root may alias *anything* else.
    Opaque(u32),
}

/// `root + Σ terms + stride·n + base`, terms sorted by value id.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Lin {
    root: Option<Root>,
    terms: Vec<(u32, i64)>,
    stride: i64,
    base: i64,
}

impl Lin {
    fn constant(c: i64) -> Self {
        Lin {
            root: None,
            terms: Vec::new(),
            stride: 0,
            base: c,
        }
    }

    fn of_root(root: Root) -> Self {
        Lin {
            root: Some(root),
            terms: Vec::new(),
            stride: 0,
            base: 0,
        }
    }

    fn add(mut self, other: Lin) -> Option<Lin> {
        if self.root.is_some() && other.root.is_some() {
            return None;
        }
        if self.root.is_none() {
            self.root = other.root;
        }
        self.stride = self.stride.checked_add(other.stride)?;
        self.base = self.base.checked_add(other.base)?;
        for (v, c) in other.terms {
            match self.terms.iter_mut().find(|(w, _)| *w == v) {
                Some(e) => e.1 = e.1.checked_add(c)?,
                None => self.terms.push((v, c)),
            }
        }
        self.terms.retain(|(_, c)| *c != 0);
        self.terms.sort_unstable();
        Some(self)
    }

    fn scale(mut self, k: i64) -> Option<Lin> {
        if self.root.is_some() {
            return None;
        }
        self.stride = self.stride.checked_mul(k)?;
        self.base = self.base.checked_mul(k)?;
        for t in &mut self.terms {
            t.1 = t.1.checked_mul(k)?;
        }
        self.terms.retain(|(_, c)| *c != 0);
        Some(self)
    }

    fn same_shape(&self, other: &Lin) -> bool {
        self.root == other.root && self.terms == other.terms && self.stride == other.stride
    }
}

/// Per-function definition table: value id → (block index, instruction index).
struct Defs {
    at: Vec<Option<(u32, u32)>>,
}

impl Defs {
    fn build(func: &IrFunction, bound: usize) -> Self {
        let mut at = vec![None; bound];
        for (bi, b) in func.blocks.iter().enumerate() {
            for (ii, inst) in b.instructions.iter().enumerate() {
                if let Some(d) = inst.dest() {
                    if (d.0 as usize) < bound {
                        at[d.0 as usize] = Some((bi as u32, ii as u32));
                    }
                }
            }
        }
        Defs { at }
    }

    #[inline]
    fn get(&self, v: Value) -> Option<(usize, usize)> {
        self.at
            .get(v.0 as usize)
            .copied()
            .flatten()
            .map(|(b, i)| (b as usize, i as usize))
    }
}

struct Ctx<'a> {
    func: &'a IrFunction,
    dom: &'a DominanceChecker,
    idom: &'a [usize],
    defs: &'a Defs,
    globals: &'a FxHashMap<String, usize>,
    ptr_ty_size: usize,
    env: Env,
    /// Values with more than one definition (see run_round's MULTI-DEF
    /// GUARD comment): position-dependent content, refused by the
    /// position-independent rewrites.
    multi_def: &'a crate::common::fx_hash::FxHashSet<u32>,
}

struct LoopShape<'a> {
    lp: &'a NaturalLoop,
    header: usize,
    preheader: usize,
    latch: usize,
    preheader_label: BlockId,
    latch_label: BlockId,
    exiting: Vec<usize>,
}

fn const_i64(c: &IrConst) -> Option<i64> {
    match c {
        IrConst::I64(v) => Some(*v),
        IrConst::I32(v) => Some(*v as i64),
        IrConst::I16(v) => Some(*v as i64),
        IrConst::I8(v) => Some(*v as i64),
        _ => None,
    }
}

impl<'a> Ctx<'a> {
    #[inline]
    fn inst(&self, b: usize, i: usize) -> &Instruction {
        &self.func.blocks[b].instructions[i]
    }

    fn in_loop(&self, lp: &NaturalLoop, v: Value) -> bool {
        match self.defs.get(v) {
            Some((b, _)) => lp.contains(b),
            None => false,
        }
    }

    fn is_ptr_width_int(&self, ty: IrType) -> bool {
        ty.is_integer() && ty.size() == self.ptr_ty_size
    }

    /// Classify a loop-invariant value as a pointer root or an integer term.
    fn invariant(&self, v: Value) -> Option<Lin> {
        let mut cur = v;
        for _ in 0..LIN_FUEL {
            // A value without a definition (never happens for well-formed
            // SSA; parameters arrive via `ParamRef`) fails closed.
            let (b, i) = self.defs.get(cur)?;
            match self.inst(b, i) {
                Instruction::GlobalAddr { name, .. } => {
                    return Some(Lin::of_root(Root::Global(name.clone())));
                }
                Instruction::Alloca { dest, .. } => {
                    return Some(Lin::of_root(Root::Alloca(dest.0)));
                }
                Instruction::Copy {
                    src: Operand::Value(s),
                    ..
                } => cur = *s,
                Instruction::Copy {
                    src: Operand::Const(c),
                    ..
                } => return const_i64(c).map(Lin::constant),
                Instruction::GetElementPtr { base, offset, .. } => {
                    let bl = self.invariant(*base)?;
                    bl.root.as_ref()?;
                    let ol = self.invariant_operand(offset)?;
                    if ol.root.is_some() {
                        return None;
                    }
                    return bl.add(ol);
                }
                Instruction::BinOp {
                    op, lhs, rhs, ty, ..
                } if self.is_ptr_width_int(*ty) => {
                    return match op {
                        IrBinOp::Add => {
                            let a = self.invariant_operand(lhs)?;
                            a.add(self.invariant_operand(rhs)?)
                        }
                        IrBinOp::Sub => {
                            let a = self.invariant_operand(lhs)?;
                            a.add(self.invariant_operand(rhs)?.scale(-1)?)
                        }
                        IrBinOp::Shl => {
                            let Operand::Const(c) = rhs else { return None };
                            let k = const_i64(c)?;
                            if !(0..=31).contains(&k) {
                                return None;
                            }
                            self.invariant_operand(lhs)?.scale(1i64 << k)
                        }
                        IrBinOp::Mul => {
                            let (x, c) = match (lhs, rhs) {
                                (x, Operand::Const(c)) => (x, c),
                                (Operand::Const(c), x) => (x, c),
                                _ => return None,
                            };
                            self.invariant_operand(x)?.scale(const_i64(c)?)
                        }
                        // Any other pointer-width integer op: an opaque term.
                        _ => Some(Lin {
                            root: None,
                            terms: vec![(cur.0, 1)],
                            stride: 0,
                            base: 0,
                        }),
                    };
                }
                Instruction::Cast {
                    src: Operand::Value(sv),
                    from_ty,
                    to_ty,
                    ..
                // Same-width peel, and sound for the same reason
                // `IrType::cast_preserves_offset_value` admits the pointer-ring
                // reinterpretation: this whole analysis only ever follows
                // pointer-width integers (`is_ptr_width_int` gates every BinOp
                // arm and the fallback below), so a same-width integer/pointer
                // cast here IS a cast inside the pointer ring and cannot change
                // the value the address expression denotes. A sub-pointer-width
                // chain terminates in the `_ =>` arm instead. Do not widen this
                // condition without re-establishing that invariant.
                } if from_ty.size() == to_ty.size()
                    && (to_ty.is_integer() || *to_ty == IrType::Ptr)
                    && (from_ty.is_integer() || *from_ty == IrType::Ptr) =>
                {
                    cur = *sv
                }
                inst => {
                    return match inst.result_type() {
                        Some(IrType::Ptr) => Some(Lin::of_root(Root::Opaque(cur.0))),
                        Some(ty) if self.is_ptr_width_int(ty) => Some(Lin {
                            root: None,
                            terms: vec![(cur.0, 1)],
                            stride: 0,
                            base: 0,
                        }),
                        _ => None,
                    };
                }
            }
        }
        None
    }

    fn invariant_operand(&self, op: &Operand) -> Option<Lin> {
        match op {
            Operand::Const(c) => const_i64(c).map(Lin::constant),
            Operand::Value(v) => self.invariant(*v),
        }
    }

    /// Latch-side step of a header phi: `next == phi + c` (pointer-width
    /// integer add/sub of a constant, or a GEP by a constant byte offset).
    /// Copies are looked through.
    fn phi_step(&self, lp: &NaturalLoop, phi: Value, next: &Operand) -> Option<i64> {
        let &Operand::Value(mut cur) = next else {
            return None;
        };
        for _ in 0..LIN_FUEL {
            let (b, i) = self.defs.get(cur)?;
            if !lp.contains(b) {
                return None;
            }
            match self.inst(b, i) {
                Instruction::Copy {
                    src: Operand::Value(s),
                    ..
                } => cur = *s,
                Instruction::BinOp {
                    op: IrBinOp::Add,
                    lhs,
                    rhs,
                    ty,
                    ..
                } if self.is_ptr_width_int(*ty) => {
                    return match (lhs, rhs) {
                        (Operand::Value(v), Operand::Const(c)) if *v == phi => const_i64(c),
                        (Operand::Const(c), Operand::Value(v)) if *v == phi => const_i64(c),
                        _ => None,
                    };
                }
                Instruction::BinOp {
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(v),
                    rhs: Operand::Const(c),
                    ty,
                    ..
                } if *v == phi && self.is_ptr_width_int(*ty) => return const_i64(c)?.checked_neg(),
                Instruction::GetElementPtr {
                    base,
                    offset: Operand::Const(c),
                    ..
                } if *base == phi => return const_i64(c),
                _ => return None,
            }
        }
        None
    }

    /// Affine normalisation of an operand relative to `sh`'s loop.
    fn lin(&self, sh: &LoopShape, op: &Operand, fuel: u32) -> Option<Lin> {
        if fuel == 0 {
            return None;
        }
        let v = match op {
            Operand::Const(c) => return const_i64(c).map(Lin::constant),
            Operand::Value(v) => *v,
        };
        if !self.in_loop(sh.lp, v) {
            return self.invariant(v);
        }
        let (b, i) = self.defs.get(v)?;
        match self.inst(b, i) {
            Instruction::Phi { incoming, ty, .. } => {
                if b != sh.header || incoming.len() != 2 {
                    return None;
                }
                if !(*ty == IrType::Ptr || self.is_ptr_width_int(*ty)) {
                    return None;
                }
                let (init, next) = match (&incoming[0], &incoming[1]) {
                    ((a, la), (n, ln)) if *la == sh.preheader_label && *ln == sh.latch_label => {
                        (a, n)
                    }
                    ((n, ln), (a, la)) if *la == sh.preheader_label && *ln == sh.latch_label => {
                        (a, n)
                    }
                    _ => return None,
                };
                let step = self.phi_step(sh.lp, v, next)?;
                let mut l = self.lin(sh, init, fuel - 1)?;
                l.stride = l.stride.checked_add(step)?;
                Some(l)
            }
            Instruction::Copy { src, .. } => self.lin(sh, src, fuel - 1),
            Instruction::Cast {
                src,
                from_ty,
                to_ty,
                ..
            } => {
                // Same-width int↔int / int↔ptr reinterpretations are linear;
                // narrowing or widening is not (wrap / sign extension).
                let same = from_ty.size() == to_ty.size()
                    && (to_ty.is_integer() || *to_ty == IrType::Ptr)
                    && (from_ty.is_integer() || *from_ty == IrType::Ptr);
                if same {
                    self.lin(sh, src, fuel - 1)
                } else {
                    None
                }
            }
            Instruction::GetElementPtr { base, offset, .. } => {
                let bl = self.lin(sh, &Operand::Value(*base), fuel - 1)?;
                bl.root.as_ref()?;
                let ol = self.lin(sh, offset, fuel - 1)?;
                if ol.root.is_some() {
                    return None;
                }
                bl.add(ol)
            }
            Instruction::BinOp {
                op, lhs, rhs, ty, ..
            } => {
                if !self.is_ptr_width_int(*ty) {
                    return None;
                }
                match op {
                    IrBinOp::Add => {
                        let a = self.lin(sh, lhs, fuel - 1)?;
                        let b = self.lin(sh, rhs, fuel - 1)?;
                        a.add(b)
                    }
                    IrBinOp::Sub => {
                        let a = self.lin(sh, lhs, fuel - 1)?;
                        let b = self.lin(sh, rhs, fuel - 1)?.scale(-1)?;
                        a.add(b)
                    }
                    IrBinOp::Shl => {
                        let Operand::Const(c) = rhs else { return None };
                        let k = const_i64(c)?;
                        if !(0..=31).contains(&k) {
                            return None;
                        }
                        self.lin(sh, lhs, fuel - 1)?.scale(1i64 << k)
                    }
                    IrBinOp::Mul => {
                        let (x, c) = match (lhs, rhs) {
                            (x, Operand::Const(c)) => (x, c),
                            (Operand::Const(c), x) => (x, c),
                            _ => return None,
                        };
                        let k = const_i64(c)?;
                        self.lin(sh, x, fuel - 1)?.scale(k)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Is a preheader load of `addr_L(0)` guaranteed not to fault?
    fn preheader_load_safe(&self, sh: &LoopShape, l: &Lin, size: usize, load_block: usize) -> bool {
        // (a) in-bounds access of an object with statically known size.
        if l.terms.is_empty() {
            let obj_size = match &l.root {
                Some(Root::Global(name)) => self.globals.get(name).copied(),
                Some(Root::Alloca(id)) => match self.defs.get(Value(*id)) {
                    Some((b, i)) => match self.inst(b, i) {
                        Instruction::Alloca { size, .. } => Some(*size),
                        _ => None,
                    },
                    None => None,
                },
                _ => None,
            };
            if let Some(obj) = obj_size {
                if obj > 0 && l.base >= 0 && (l.base as u128) + (size as u128) <= obj as u128 {
                    return true;
                }
            }
        }
        // (b) the load executes before any exit whenever the loop is entered.
        if self.dom.dominates(load_block, sh.latch)
            && sh
                .exiting
                .iter()
                .all(|&e| self.dom.dominates(load_block, e))
        {
            return true;
        }
        // (c) some non-volatile access of the same address (same root, same
        // invariant terms, same byte offset, at least as wide) already
        // executed on every path to the preheader: `a[n] = k; for (i = n-1;
        // ...) a[i] = f(a[i+1])`. Walk the preheader and its dominators.
        if self.dominating_access_covers(sh, l, size) {
            return true;
        }
        // (d) the header's exit test is a compare of a header phi with a
        // constant init against a constant, and it passes on the first
        // iteration: the body (and the load, if it dominates the latch)
        // executes at least once whenever the preheader does.
        self.dom.dominates(load_block, sh.latch) && self.first_trip_proven(sh)
    }

    fn dominating_access_covers(&self, sh: &LoopShape, l: &Lin, size: usize) -> bool {
        const BUDGET: usize = 256;
        let mut seen = 0usize;
        let mut b = sh.preheader;
        loop {
            for inst in self.func.blocks[b].instructions.iter().rev() {
                seen += 1;
                if seen > BUDGET {
                    return false;
                }
                let (ptr, ty, vol, seg) = match inst {
                    Instruction::Load {
                        ptr,
                        ty,
                        volatile,
                        seg_override,
                        ..
                    }
                    | Instruction::Store {
                        ptr,
                        ty,
                        volatile,
                        seg_override,
                        ..
                    } => (*ptr, *ty, *volatile, *seg_override),
                    _ => continue,
                };
                if vol || seg != AddressSpace::Default || ty.size() < size {
                    continue;
                }
                let Some(al) = self.invariant(ptr) else {
                    continue;
                };
                if al.root == l.root && al.terms == l.terms && al.stride == 0 && al.base == l.base {
                    return true;
                }
            }
            let idom = self.idom[b];
            if idom == b || idom == usize::MAX || idom >= self.func.blocks.len() {
                return false;
            }
            b = idom;
        }
    }

    fn first_trip_proven(&self, sh: &LoopShape) -> bool {
        use crate::ir::reexports::{IrCmpOp, Terminator};
        let header = &self.func.blocks[sh.header];
        let Terminator::CondBranch {
            cond: Operand::Value(cv),
            true_label,
            false_label,
        } = &header.terminator
        else {
            return false;
        };
        let Some((cb, ci)) = self.defs.get(*cv) else {
            return false;
        };
        if cb != sh.header {
            return false;
        }
        let Instruction::Cmp {
            op, lhs, rhs, ty, ..
        } = self.inst(cb, ci)
        else {
            return false;
        };
        if !ty.is_integer() {
            return false;
        }
        // Resolve each side to its first-iteration constant value.
        let first = |o: &Operand| -> Option<i128> {
            match o {
                Operand::Const(c) => const_i64(c).map(|v| v as i128),
                Operand::Value(v) => {
                    let (b, i) = self.defs.get(*v)?;
                    if b != sh.header {
                        return None;
                    }
                    let Instruction::Phi { incoming, .. } = self.inst(b, i) else {
                        return None;
                    };
                    let (init, _) = incoming.iter().find(|(_, l)| *l == sh.preheader_label)?;
                    match init {
                        Operand::Const(c) => const_i64(c).map(|v| v as i128),
                        _ => None,
                    }
                }
            }
        };
        let (Some(a), Some(b)) = (first(lhs), first(rhs)) else {
            return false;
        };
        let bits = (ty.size() * 8) as u32;
        let mask: i128 = if bits >= 128 { -1 } else { (1i128 << bits) - 1 };
        let (ua, ub) = (a & mask, b & mask);
        let taken = match op {
            IrCmpOp::Eq => a == b,
            IrCmpOp::Ne => a != b,
            IrCmpOp::Slt => a < b,
            IrCmpOp::Sle => a <= b,
            IrCmpOp::Sgt => a > b,
            IrCmpOp::Sge => a >= b,
            IrCmpOp::Ult => ua < ub,
            IrCmpOp::Ule => ua <= ub,
            IrCmpOp::Ugt => ua > ub,
            IrCmpOp::Uge => ua >= ub,
        };
        let label_to_idx = |l: &BlockId| self.func.blocks.iter().position(|bb| bb.label == *l);
        let target = if taken { true_label } else { false_label };
        match label_to_idx(target) {
            Some(t) => sh.lp.contains(t) && t != sh.header,
            None => false,
        }
    }
}

/// Instructions the analysis models precisely. Anything else that could
/// touch memory rejects the loop (default-closed, see `store_load_forward.rs`).
fn is_modelled(inst: &Instruction) -> bool {
    matches!(
        inst,
        Instruction::Load { .. }
            | Instruction::Store { .. }
            | Instruction::BinOp { .. }
            | Instruction::UnaryOp { .. }
            | Instruction::Cmp { .. }
            | Instruction::GetElementPtr { .. }
            | Instruction::Cast { .. }
            | Instruction::Copy { .. }
            | Instruction::GlobalAddr { .. }
            | Instruction::Phi { .. }
            | Instruction::Select { .. }
            | Instruction::ParamRef { .. }
            | Instruction::LabelAddr { .. }
    )
}

struct MemOp {
    block: usize,
    idx: usize,
    is_store: bool,
    volatile: bool,
    seg: AddressSpace,
    ty: IrType,
    lin: Option<Lin>,
}

struct Rewrite {
    load_block: usize,
    load_idx: usize,
    load_dest: Value,
    ty: IrType,
    store_val: Operand,
    lin0: Lin,
}

/// Can store `t` ever overlap load address `l` (any iteration pair)?
fn roots_disjoint(a: &Option<Root>, b: &Option<Root>) -> bool {
    match (a, b) {
        (Some(Root::Global(x)), Some(Root::Global(y))) => x != y,
        (Some(Root::Alloca(x)), Some(Root::Alloca(y))) => x != y,
        (Some(Root::Global(_)), Some(Root::Alloca(_)))
        | (Some(Root::Alloca(_)), Some(Root::Global(_))) => true,
        _ => false,
    }
}

/// Conservative: `true` unless disjointness is proven.
fn may_overlap(t: &MemOp, l: &Lin, l_size: usize) -> bool {
    let Some(tl) = &t.lin else { return true };
    let t_size = t.ty.size();
    if t_size == 0 {
        return true;
    }
    match (&tl.root, &l.root) {
        (Some(Root::Global(a)), Some(Root::Global(b))) if a != b => return false,
        (Some(Root::Alloca(a)), Some(Root::Alloca(b))) if a != b => return false,
        (Some(Root::Global(_)), Some(Root::Alloca(_)))
        | (Some(Root::Alloca(_)), Some(Root::Global(_))) => return false,
        (Some(Root::Opaque(_)), _) | (_, Some(Root::Opaque(_))) => {
            // An opaque pointer may alias any other object; only the same
            // SSA pointer with the same shape can be reasoned about.
            if tl.root != l.root {
                return true;
            }
        }
        _ => {}
    }
    if !tl.same_shape(l) || l.stride == 0 {
        return true;
    }
    let a = l.stride.unsigned_abs() as i128;
    let d = ((tl.base as i128 - l.base as i128) % a + a) % a; // in [0, a)
    let t_end = d + t_size as i128;
    let l_size = l_size as i128;
    // Within one stride period T occupies [d, d+t_size) and L occupies
    // [0, l_size). They overlap when T starts inside L's window, or when T
    // wraps past the period end back into [0, t_end - a).
    d < l_size || t_end > a
}

/// Can store `t` modify `L_prev(0)` before iteration 0's load, or modify
/// `L_next(n) == L_prev(n+1)` between `L_next(n)` in iteration `n` and
/// `L_prev(n+1)` in iteration `n+1`? Conservative: `true` unless disjointness
/// is proven.
fn store_interferes_between_load_pair(t: &MemOp, pl: &Lin, nl: &Lin, size: usize) -> bool {
    if t.volatile {
        return true;
    }
    if !may_overlap(t, pl, size) {
        return false;
    }
    let Some(tl) = &t.lin else {
        return true;
    };
    let t_size = t.ty.size();
    if t_size == 0 || !tl.same_shape(pl) || tl.stride != pl.stride {
        return true;
    }
    let t_lo = tl.base as i128;
    let t_hi = t_lo + t_size as i128;
    let p_lo = pl.base as i128;
    let p_hi = p_lo + size as i128;
    let n_lo = nl.base as i128;
    let n_hi = n_lo + size as i128;
    // t(0) vs L_prev(0) and t(n+1) vs L_prev(n+1):
    let hits_prev = t_lo < p_hi && p_lo < t_hi;
    // t(n) vs L_next(n) (= L_prev(n+1)):
    let hits_next = t_lo < n_hi && n_lo < t_hi;
    hits_prev || hits_next
}

/// Phase 2 of `plan_loop`: sliding-window load-to-load predictive commoning.
/// When two non-volatile loads access the same affine stream one stride apart
/// (`L_prev(n+1) == L_next(n)`), `L_next` dominates the latch, no store can
/// modify the cell between `L_next(n)` and `L_prev(n+1)` (or before
/// `L_prev(0)`), and loading `L_prev(0)` in the preheader cannot fault, carry
/// `L_next`'s value around the back edge in a header phi and delete `L_prev`.
fn plan_load_to_load(
    cx: &Ctx,
    sh: &LoopShape,
    ops: &[MemOp],
    claimed_loads: &mut FxHashSet<(usize, usize)>,
    remaining_phis: &mut usize,
    out: &mut Vec<Rewrite>,
) {
    // Shift-register phis only pay off in compact loops with spare GPR budget;
    // adding carried values across large or already-unrolled loop bodies can
    // spill to the stack and trade an L1D load for a stack store+load pair.
    let body_insts: usize = sh
        .lp
        .body
        .iter()
        .map(|&b| cx.func.blocks[b].instructions.len())
        .sum();
    let existing_phis = cx.func.blocks[sh.header]
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::Phi { .. }))
        .count();
    let predcom_budget = 6usize.saturating_sub(existing_phis);
    if body_insts > 40 || existing_phis > 4 || predcom_budget == 0 {
        return;
    }
    let phase1_lins: Vec<Lin> = out.iter().map(|rw| rw.lin0.clone()).collect();
    let max_add = (*remaining_phis)
        .min(predcom_budget)
        .min(MAX_LOAD_FWD_PER_LOOP);
    let mut added_here = 0usize;
    for (pi, lp) in ops.iter().enumerate() {
        if added_here >= max_add || *remaining_phis == 0 || out.len() >= MAX_REWRITES {
            return;
        }
        if lp.is_store || lp.volatile || lp.seg != AddressSpace::Default {
            continue;
        }
        if claimed_loads.contains(&(lp.block, lp.idx)) {
            continue;
        }
        let Some(pl) = &lp.lin else { continue };
        if pl.root.is_none() || pl.stride == 0 {
            continue;
        }
        // Only carry load-to-load shifts on a read-only stream (stencil / FIR)
        // or on a stream already chain-forwarded from a store (multi-tap IIR).
        let stream_read_only = !ops.iter().any(|t| {
            t.is_store
                && t.lin
                    .as_ref()
                    .is_none_or(|tl| !roots_disjoint(&tl.root, &pl.root))
        });
        let chained_from_store_fwd = phase1_lins.iter().any(|sl| sl.same_shape(pl));
        if !stream_read_only && !chained_from_store_fwd {
            continue;
        }
        let size = lp.ty.size();
        if size == 0 || (pl.stride.unsigned_abs() as usize) < size {
            continue;
        }
        let Some(expected_next_base) = pl.base.checked_add(pl.stride) else {
            continue;
        };
        let Some(ln) = ops.iter().enumerate().find_map(|(ni, cand)| {
            if ni == pi
                || cand.is_store
                || cand.volatile
                || cand.seg != AddressSpace::Default
                || cand.ty != lp.ty
                || !cx.dom.dominates(cand.block, sh.latch)
            {
                return None;
            }
            let nl = cand.lin.as_ref()?;
            (nl.same_shape(pl) && nl.base == expected_next_base).then_some(cand)
        }) else {
            continue;
        };
        let Some(nl) = &ln.lin else { continue };
        if ops
            .iter()
            .any(|t| t.is_store && store_interferes_between_load_pair(t, pl, nl, size))
        {
            continue;
        }
        if !cx.preheader_load_safe(sh, pl, size, lp.block) {
            continue;
        }
        let Instruction::Load {
            dest: prev_dest, ..
        } = cx.inst(lp.block, lp.idx)
        else {
            continue;
        };
        let Instruction::Load {
            dest: next_dest, ..
        } = cx.inst(ln.block, ln.idx)
        else {
            continue;
        };
        if cx.multi_def.contains(&prev_dest.0) || cx.multi_def.contains(&next_dest.0) {
            continue;
        }
        claimed_loads.insert((lp.block, lp.idx));
        out.push(Rewrite {
            load_block: lp.block,
            load_idx: lp.idx,
            load_dest: *prev_dest,
            ty: lp.ty,
            store_val: Operand::Value(*next_dest),
            lin0: pl.clone(),
        });
        added_here += 1;
        *remaining_phis -= 1;
        if cx.env.debug {
            lccc::cli::stderr_line(format_args!(
                "[lcfwd] {}: loop@{} forward load b{}i{} -> load b{}i{} ({:?}, stride {}, base {})",
                cx.func.name,
                sh.header,
                ln.block,
                ln.idx,
                lp.block,
                lp.idx,
                lp.ty,
                pl.stride,
                pl.base
            ));
        }
    }
}

fn plan_loop(cx: &Ctx, sh: &LoopShape, out: &mut Vec<Rewrite>) {
    // Register-pressure guard.
    let carried = cx.func.blocks[sh.header]
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::Phi { .. }))
        .count();
    let mut remaining_phis = MAX_CARRIED_PHIS.saturating_sub(carried);
    if remaining_phis == 0 {
        return;
    }
    let mut ops: Vec<MemOp> = Vec::new();
    let mut blocks: Vec<usize> = sh.lp.body.iter().copied().collect();
    blocks.sort_unstable();
    for &b in &blocks {
        for (i, inst) in cx.func.blocks[b].instructions.iter().enumerate() {
            if !is_modelled(inst) {
                if cx.env.debug {
                    lccc::cli::stderr_line(format_args!(
                        "[lcfwd] {}: loop@{} rejected: unmodelled memory effect {:?}",
                        cx.func.name,
                        sh.header,
                        std::mem::discriminant(inst)
                    ));
                }
                return;
            }
            match inst {
                Instruction::Load {
                    ptr,
                    ty,
                    seg_override,
                    volatile,
                    ..
                } => ops.push(MemOp {
                    block: b,
                    idx: i,
                    is_store: false,
                    volatile: *volatile,
                    seg: *seg_override,
                    ty: *ty,
                    lin: cx.lin(sh, &Operand::Value(*ptr), LIN_FUEL),
                }),
                Instruction::Store {
                    ptr,
                    ty,
                    seg_override,
                    volatile,
                    ..
                } => ops.push(MemOp {
                    block: b,
                    idx: i,
                    is_store: true,
                    volatile: *volatile,
                    seg: *seg_override,
                    ty: *ty,
                    lin: cx.lin(sh, &Operand::Value(*ptr), LIN_FUEL),
                }),
                _ => {}
            }
        }
    }
    if !ops.iter().any(|o| !o.is_store) {
        return;
    }
    let mut claimed_loads: FxHashSet<(usize, usize)> = FxHashSet::default();
    for (si, s) in ops.iter().enumerate() {
        if remaining_phis == 0 {
            return;
        }
        if !s.is_store || s.volatile || s.seg != AddressSpace::Default {
            continue;
        }
        let Some(sl) = &s.lin else { continue };
        if sl.root.is_none() || sl.stride == 0 {
            continue;
        }
        if !cx.dom.dominates(s.block, sh.latch) {
            continue;
        }
        let size = s.ty.size();
        if size == 0 || (sl.stride.unsigned_abs() as usize) < size {
            continue;
        }
        for l in ops.iter() {
            if l.is_store || l.volatile || l.seg != AddressSpace::Default || l.ty != s.ty {
                continue;
            }
            if claimed_loads.contains(&(l.block, l.idx)) {
                continue;
            }
            let Some(ll) = &l.lin else { continue };
            if !ll.same_shape(sl) || ll.base.checked_add(sl.stride) != Some(sl.base) {
                continue;
            }
            // Candidate pair: L(n+1) == S(n). Every other store must be
            // provably disjoint from L across all iterations.
            let conflict = ops
                .iter()
                .enumerate()
                .filter(|(ti, t)| *ti != si && t.is_store)
                .find(|(_, t)| may_overlap(t, ll, size));
            if let Some((_, t)) = conflict {
                if cx.env.debug {
                    lccc::cli::stderr_line(format_args!(
                        "[lcfwd] {}: loop@{} pair (load b{}i{}, store b{}i{}) rejected: \
                         store b{}i{} may alias (load {:?}, store {:?})",
                        cx.func.name,
                        sh.header,
                        l.block,
                        l.idx,
                        s.block,
                        s.idx,
                        t.block,
                        t.idx,
                        ll,
                        t.lin
                    ));
                }
                continue;
            }
            if !cx.preheader_load_safe(sh, ll, size, l.block) {
                if cx.env.debug {
                    lccc::cli::stderr_line(format_args!(
                        "[lcfwd] {}: loop@{} pair (load b{}i{}, store b{}i{}) rejected: \
                         preheader load not provably safe",
                        cx.func.name, sh.header, l.block, l.idx, s.block, s.idx
                    ));
                }
                continue;
            }
            let Instruction::Load { dest, .. } = cx.inst(l.block, l.idx) else {
                continue;
            };
            let Instruction::Store { val, .. } = cx.inst(s.block, s.idx) else {
                continue;
            };
            // MULTI-DEF GUARD: see run_round. store_val feeds the header
            // phi's latch incoming; load_dest is renamed function-wide.
            let store_val_multi_def = match val {
                Operand::Value(v) => cx.multi_def.contains(&v.0),
                Operand::Const(_) => false,
            };
            if store_val_multi_def || cx.multi_def.contains(&dest.0) {
                if cx.env.debug {
                    lccc::cli::stderr_line(format_args!(
                        "[lcfwd] {}: loop@{} pair (load b{}i{}, store b{}i{}) rejected: \
                         multi-def operand",
                        cx.func.name, sh.header, l.block, l.idx, s.block, s.idx
                    ));
                }
                continue;
            }
            claimed_loads.insert((l.block, l.idx));
            out.push(Rewrite {
                load_block: l.block,
                load_idx: l.idx,
                load_dest: *dest,
                ty: l.ty,
                store_val: val.clone(),
                lin0: ll.clone(),
            });
            remaining_phis -= 1;
            if cx.env.debug {
                lccc::cli::stderr_line(format_args!(
                    "[lcfwd] {}: loop@{} forward store b{}i{} -> load b{}i{} ({:?}, stride {}, base {})",
                    cx.func.name,
                    sh.header,
                    s.block,
                    s.idx,
                    l.block,
                    l.idx,
                    l.ty,
                    ll.stride,
                    ll.base
                ));
            }
            if out.len() >= MAX_REWRITES {
                return;
            }
            break; // one load per store per round
        }
    }
    if cx.env.load_predcom && remaining_phis > 0 && out.len() < MAX_REWRITES {
        plan_load_to_load(cx, sh, &ops, &mut claimed_loads, &mut remaining_phis, out);
    }
}

fn alloc_value(func: &mut IrFunction) -> Value {
    let v = Value(func.next_value_id);
    func.next_value_id += 1;
    v
}

fn push_inst(func: &mut IrFunction, block: usize, inst: Instruction) {
    let at = func.blocks[block].instructions.len();
    func.blocks[block].insert_inst_inline(
        at,
        inst,
        Span::dummy(),
        crate::ir::instruction::NO_INLINE_INSTANCE,
    );
}

fn insert_inst(func: &mut IrFunction, block: usize, at: usize, inst: Instruction) {
    func.blocks[block].insert_inst_inline(
        at,
        inst,
        Span::dummy(),
        crate::ir::instruction::NO_INLINE_INSTANCE,
    );
}

fn remove_inst(func: &mut IrFunction, block: usize, at: usize) {
    func.blocks[block].remove_inst(at);
}

/// Build `root + Σ c_k·inv_k + base` at the end of `preheader`.
fn materialise_addr(
    func: &mut IrFunction,
    preheader: usize,
    root: Value,
    lin: &Lin,
    int_ty: IrType,
) -> Value {
    let mut ptr = root;
    if !lin.terms.is_empty() {
        let mut acc: Option<Value> = None;
        for &(v, c) in &lin.terms {
            let term = if c == 1 {
                Value(v)
            } else {
                let t = alloc_value(func);
                push_inst(
                    func,
                    preheader,
                    Instruction::BinOp {
                        dest: t,
                        op: IrBinOp::Mul,
                        lhs: Operand::Value(Value(v)),
                        rhs: Operand::Const(IrConst::I64(c)),
                        ty: int_ty,
                    },
                );
                t
            };
            acc = Some(match acc {
                None => term,
                Some(a) => {
                    let s = alloc_value(func);
                    push_inst(
                        func,
                        preheader,
                        Instruction::BinOp {
                            dest: s,
                            op: IrBinOp::Add,
                            lhs: Operand::Value(a),
                            rhs: Operand::Value(term),
                            ty: int_ty,
                        },
                    );
                    s
                }
            });
        }
        let g = alloc_value(func);
        push_inst(
            func,
            preheader,
            Instruction::GetElementPtr {
                dest: g,
                base: ptr,
                offset: Operand::Value(acc.expect("non-empty terms")),
                ty: IrType::I8,
            },
        );
        ptr = g;
    }
    if lin.base != 0 {
        let g = alloc_value(func);
        push_inst(
            func,
            preheader,
            Instruction::GetElementPtr {
                dest: g,
                base: ptr,
                offset: Operand::Const(IrConst::I64(lin.base)),
                ty: IrType::I8,
            },
        );
        ptr = g;
    }
    ptr
}

/// The SSA value that carries `lin.root`. For globals, the `GlobalAddr`
/// reachable from the load's own address chain is used — by construction it
/// dominates the loop and therefore the preheader.
fn root_value(func: &IrFunction, defs: &Defs, lin: &Lin, load_ptr: Value) -> Option<Value> {
    match lin.root.as_ref()? {
        Root::Alloca(id) | Root::Opaque(id) => Some(Value(*id)),
        Root::Global(name) => {
            let mut cur = load_ptr;
            for _ in 0..LIN_FUEL {
                let (b, i) = defs.get(cur)?;
                match &func.blocks[b].instructions[i] {
                    Instruction::GlobalAddr { dest, name: n } if n == name => return Some(*dest),
                    Instruction::GetElementPtr { base, .. } => cur = *base,
                    Instruction::Copy {
                        src: Operand::Value(s),
                        ..
                    }
                    | Instruction::Cast {
                        src: Operand::Value(s),
                        ..
                    } => cur = *s,
                    Instruction::Phi { incoming, .. } => {
                        // Follow the incoming that is defined outside the
                        // phi's own block (the init side).
                        let mut next = None;
                        for (o, _) in incoming {
                            if let Operand::Value(s) = o {
                                if defs.get(*s).map(|(db, _)| db) != Some(b) {
                                    next = Some(*s);
                                    break;
                                }
                            }
                        }
                        cur = next?;
                    }
                    _ => return None,
                }
            }
            None
        }
    }
}

fn run_round(func: &mut IrFunction, globals: &FxHashMap<String, usize>, env: Env) -> usize {
    let cfg = CfgAnalysis::build(func);
    let loops = loop_analysis::find_merged_natural_loops(
        func.blocks.len(),
        &cfg.preds,
        &cfg.succs,
        &cfg.idom,
    );
    if loops.is_empty() {
        return 0;
    }
    let bound = func.sound_next_value_id();
    func.next_value_id = bound;
    let dom = DominanceChecker::new(func.blocks.len(), &cfg.idom);
    let defs = Defs::build(func, bound as usize);
    // MULTI-DEF GUARD (gvn/copy_prop class): both rewrite directions here
    // are position-independent and therefore unsound through a multi-def
    // value id (post-phi coalescing web — content changes at each
    // redefinition):
    //  * `store_val` becomes the header phi's LATCH incoming — it reads the
    //    value at the LATCH END; if the id is redefined between the store
    //    and the latch end, the phi carries the redefined content while the
    //    memory still holds the stored one.
    //  * `load_dest`'s uses are renamed function-wide onto the fresh phi;
    //    uses after the dest's OTHER definitions expect those contents.
    // Refuse both shapes and keep the load.
    let multi_def = super::gvn::find_multi_def_values(func);
    let ptr_ty_size = target_ptr_size();
    let int_ty = if ptr_ty_size == 8 {
        IrType::I64
    } else {
        IrType::I32
    };

    struct Plan {
        header: usize,
        preheader: usize,
        ph_label: BlockId,
        latch_label: BlockId,
        rewrites: Vec<Rewrite>,
    }
    let mut plans: Vec<Plan> = Vec::new();
    {
        let cx = Ctx {
            func: &*func,
            dom: &dom,
            idom: &cfg.idom,
            defs: &defs,
            globals,
            ptr_ty_size,
            env,
            multi_def: &multi_def,
        };
        for lp in &loops {
            let Some(preheader) = lp.find_preheader(&cfg.preds) else {
                continue;
            };
            let Some(latch) = lp.single_latch(&cfg.preds) else {
                continue;
            };
            let sh = LoopShape {
                lp,
                header: lp.header,
                preheader,
                latch,
                preheader_label: func.blocks[preheader].label,
                latch_label: func.blocks[latch].label,
                exiting: lp.exiting_blocks(&cfg.succs),
            };
            let mut rewrites = Vec::new();
            plan_loop(&cx, &sh, &mut rewrites);
            if !rewrites.is_empty() {
                plans.push(Plan {
                    header: sh.header,
                    preheader,
                    ph_label: sh.preheader_label,
                    latch_label: sh.latch_label,
                    rewrites,
                });
            }
        }
    }
    if plans.is_empty() {
        return 0;
    }

    // Resolve roots before mutating any block so `defs` and recorded
    // `load_idx` positions stay exact even when multiple rewrites insert phis
    // into the same loop header.
    let resolved_roots: Vec<Vec<Option<Value>>> = plans
        .iter()
        .map(|plan| {
            plan.rewrites
                .iter()
                .map(|rw| {
                    let Instruction::Load { ptr: load_ptr, .. } =
                        func.blocks[rw.load_block].instructions[rw.load_idx]
                    else {
                        return None;
                    };
                    root_value(func, &defs, &rw.lin0, load_ptr)
                })
                .collect()
        })
        .collect();

    // Apply. Loads are deleted last, from high to low index, so recorded
    // positions stay valid; renames are applied globally at the end (a
    // load's dest may be another rewrite's store value).
    let mut rename: FxHashMap<u32, Value> = FxHashMap::default();
    let mut deletions: Vec<(usize, usize)> = Vec::new();
    let mut header_inserted: FxHashMap<usize, usize> = FxHashMap::default();
    let mut applied = 0usize;
    for (plan, roots) in plans.into_iter().zip(resolved_roots) {
        for (rw, root_opt) in plan.rewrites.into_iter().zip(roots) {
            let Some(root) = root_opt else {
                if env.debug {
                    lccc::cli::stderr_line(format_args!(
                        "[lcfwd] {}: could not materialise root for load {:?}",
                        func.name, rw.load_dest
                    ));
                }
                continue;
            };
            let addr0 = materialise_addr(func, plan.preheader, root, &rw.lin0, int_ty);
            let q0 = alloc_value(func);
            push_inst(
                func,
                plan.preheader,
                Instruction::Load {
                    dest: q0,
                    ptr: addr0,
                    ty: rw.ty,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
            );
            let q = alloc_value(func);
            insert_inst(
                func,
                plan.header,
                0,
                Instruction::Phi {
                    dest: q,
                    ty: rw.ty,
                    incoming: vec![
                        (Operand::Value(q0), plan.ph_label),
                        (rw.store_val.clone(), plan.latch_label),
                    ],
                },
            );
            // The header phi insertion shifted every recorded index in that
            // header by one (earlier deletions and subsequent loads in the
            // same header).
            let inserted = header_inserted.entry(plan.header).or_insert(0);
            *inserted += 1;
            for d in deletions.iter_mut() {
                if d.0 == plan.header {
                    d.1 += 1;
                }
            }
            let load_idx = if rw.load_block == plan.header {
                rw.load_idx + *inserted
            } else {
                rw.load_idx
            };
            deletions.push((rw.load_block, load_idx));
            rename.insert(rw.load_dest.0, q);
            applied += 1;
        }
    }
    if applied == 0 {
        return 0;
    }
    // Resolve rename chains (q of one rewrite may be the store value of
    // another whose load was itself renamed).
    let resolve = |mut v: Value| {
        for _ in 0..LIN_FUEL {
            match rename.get(&v.0) {
                Some(n) if *n != v => v = *n,
                _ => break,
            }
        }
        v
    };
    for b in func.blocks.iter_mut() {
        for inst in b.instructions.iter_mut() {
            inst.for_each_value_use_mut(|v| *v = resolve(*v));
            inst.for_each_operand_mut(|o| {
                if let Operand::Value(v) = o {
                    *v = resolve(*v);
                }
            });
        }
        b.terminator.for_each_operand_mut(|o| {
            if let Operand::Value(v) = o {
                *v = resolve(*v);
            }
        });
    }
    deletions.sort_unstable_by(|a, b| b.cmp(a));
    deletions.dedup();
    for (b, i) in deletions {
        debug_assert!(matches!(
            func.blocks[b].instructions[i],
            Instruction::Load { .. }
        ));
        remove_inst(func, b, i);
    }
    applied
}

/// The pass with what it needs of its module, for running it on one
/// function at a time: the sizes of the global objects, which feed the
/// dereferenceability proof, and the two switches.
pub(crate) struct Forwarder {
    globals: FxHashMap<String, usize>,
    env: Env,
}

impl Forwarder {
    /// `None` under `CCC_NO_LOOP_CARRIED_FWD`.
    pub(crate) fn for_module(module: &IrModule) -> Option<Self> {
        Self::for_module_with_load_predcom(module, false)
    }

    /// Post-vectorize entry enabling read-only / store-disjoint sliding-window
    /// load-to-load predictive commoning alongside store-to-load forwarding.
    pub(crate) fn for_module_with_load_predcom(
        module: &IrModule,
        load_predcom: bool,
    ) -> Option<Self> {
        let mut env = Env::read();
        if env.disabled {
            return None;
        }
        env.load_predcom = load_predcom;
        let globals = module
            .globals
            .iter()
            .map(|g| (g.name.clone(), g.size))
            .collect();
        Some(Self { globals, env })
    }

    /// Forward in `f` to a fixpoint (or the round cap). Returns the number
    /// of loads replaced.
    pub(crate) fn run(&self, f: &mut IrFunction) -> usize {
        if f.blocks.is_empty() {
            return 0;
        }
        let mut total = 0;
        let mut converged = false;
        for _ in 0..MAX_ROUNDS {
            let n = run_round(f, &self.globals, self.env);
            if n == 0 {
                converged = true;
                break;
            }
            total += n;
        }
        if !converged {
            round_cap::note_cap_hit(round_cap::Site::LoopCarriedForward);
        }
        total
    }
}

/// Module entry (store-to-load forwarding only; safe before vectorization).
pub(crate) fn run_module(module: &mut IrModule) -> usize {
    let Some(forwarder) = Forwarder::for_module(module) else {
        return 0;
    };
    module.for_each_function(|f| forwarder.run(f))
}

/// Post-vectorize module entry with optional sliding-window load-to-load
/// predictive commoning.
pub(crate) fn run_module_with_load_predcom(module: &mut IrModule, load_predcom: bool) -> usize {
    let Some(forwarder) = Forwarder::for_module_with_load_predcom(module, load_predcom) else {
        return 0;
    };
    module.for_each_function(|f| forwarder.run(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, IrCmpOp, Terminator};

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

    fn load_i64(dest: u32, ptr: u32) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn store_i64(ptr: u32, val: Operand) -> Instruction {
        Instruction::Store {
            ptr: Value(ptr),
            val,
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn gep_i8(dest: u32, base: u32, off: Operand) -> Instruction {
        Instruction::GetElementPtr {
            dest: Value(dest),
            base: Value(base),
            offset: off,
            ty: IrType::I8,
        }
    }

    fn run_predcom(f: &mut IrFunction, globals: &FxHashMap<String, usize>) -> usize {
        let env = Env {
            disabled: false,
            debug: false,
            load_predcom: true,
        };
        let mut total = 0;
        for _ in 0..MAX_ROUNDS {
            let n = run_round(f, globals, env);
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    }

    /// Build a counted loop over global `A` (1024 bytes) reading `a[i-1], a[i], a[i+1]`
    /// and accumulating their sum (no stores): 3 loads -> 1 load + 2 shift phis.
    #[test]
    fn sliding_window_readonly_stencil_eliminates_two_loads() {
        let mut f = IrFunction::new("stencil3".to_string(), IrType::I64, vec![], false);
        f.next_value_id = 40;
        let preheader = vec![Instruction::GlobalAddr {
            dest: Value(1),
            name: "A".to_string(),
        }];
        let header = vec![
            Instruction::Phi {
                dest: Value(2),
                ty: IrType::I64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(8)), BlockId(0)),
                    (v(20), BlockId(2)),
                ],
            },
            Instruction::Phi {
                dest: Value(3),
                ty: IrType::I64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), BlockId(0)),
                    (v(19), BlockId(2)),
                ],
            },
            Instruction::Cmp {
                dest: Value(4),
                op: IrCmpOp::Slt,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(800)),
                ty: IrType::I64,
            },
        ];
        let body = vec![
            Instruction::BinOp {
                dest: Value(10),
                op: IrBinOp::Sub,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(8)),
                ty: IrType::I64,
            },
            gep_i8(11, 1, v(10)),
            load_i64(12, 11), // a[i - 1]
            gep_i8(13, 1, v(2)),
            load_i64(14, 13), // a[i]
            Instruction::BinOp {
                dest: Value(15),
                op: IrBinOp::Add,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(8)),
                ty: IrType::I64,
            },
            gep_i8(16, 1, v(15)),
            load_i64(17, 16), // a[i + 1]
            Instruction::BinOp {
                dest: Value(18),
                op: IrBinOp::Add,
                lhs: v(12),
                rhs: v(14),
                ty: IrType::I64,
            },
            Instruction::BinOp {
                dest: Value(21),
                op: IrBinOp::Add,
                lhs: v(18),
                rhs: v(17),
                ty: IrType::I64,
            },
            Instruction::BinOp {
                dest: Value(19),
                op: IrBinOp::Add,
                lhs: v(3),
                rhs: v(21),
                ty: IrType::I64,
            },
            Instruction::BinOp {
                dest: Value(20),
                op: IrBinOp::Add,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(8)),
                ty: IrType::I64,
            },
        ];
        f.blocks = vec![
            blk(0, preheader, Terminator::Branch(BlockId(1))),
            blk(
                1,
                header,
                Terminator::CondBranch {
                    cond: v(4),
                    true_label: BlockId(2),
                    false_label: BlockId(3),
                },
            ),
            blk(2, body, Terminator::Branch(BlockId(1))),
            blk(3, vec![], Terminator::Return(Some(v(3)))),
        ];
        let mut globals = FxHashMap::default();
        globals.insert("A".to_string(), 1024usize);
        let replaced = run_predcom(&mut f, &globals);
        assert_eq!(replaced, 2, "must replace a[i-1] and a[i] loads");
        let remaining_loads = f.blocks[2]
            .instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Load { .. }))
            .count();
        assert_eq!(remaining_loads, 1, "only leader load a[i+1] remains");
        let preheader_loads = f.blocks[0]
            .instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Load { .. }))
            .count();
        assert_eq!(preheader_loads, 2, "preheader primes a[0] and a[1]");
    }

    /// Two-tap recurrence `y[i] = y[i-1] + y[i-2]` eliminates BOTH loads in one
    /// pass via store-to-load (`y[i] -> y[i-1]`) + load-to-load (`y[i-1] -> y[i-2]`).
    #[test]
    fn two_tap_recurrence_eliminates_both_loads() {
        let mut f = IrFunction::new("fib".to_string(), IrType::Void, vec![], false);
        f.next_value_id = 40;
        let preheader = vec![Instruction::GlobalAddr {
            dest: Value(1),
            name: "Y".to_string(),
        }];
        let header = vec![
            Instruction::Phi {
                dest: Value(2),
                ty: IrType::I64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(16)), BlockId(0)),
                    (v(20), BlockId(2)),
                ],
            },
            Instruction::Cmp {
                dest: Value(4),
                op: IrCmpOp::Slt,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(800)),
                ty: IrType::I64,
            },
        ];
        let body = vec![
            Instruction::BinOp {
                dest: Value(10),
                op: IrBinOp::Sub,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(16)),
                ty: IrType::I64,
            },
            gep_i8(11, 1, v(10)),
            load_i64(12, 11), // y[i - 2]
            Instruction::BinOp {
                dest: Value(13),
                op: IrBinOp::Sub,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(8)),
                ty: IrType::I64,
            },
            gep_i8(14, 1, v(13)),
            load_i64(15, 14), // y[i - 1]
            Instruction::BinOp {
                dest: Value(16),
                op: IrBinOp::Add,
                lhs: v(12),
                rhs: v(15),
                ty: IrType::I64,
            },
            gep_i8(17, 1, v(2)),
            store_i64(17, v(16)), // y[i] = y[i-2] + y[i-1]
            Instruction::BinOp {
                dest: Value(20),
                op: IrBinOp::Add,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(8)),
                ty: IrType::I64,
            },
        ];
        f.blocks = vec![
            blk(0, preheader, Terminator::Branch(BlockId(1))),
            blk(
                1,
                header,
                Terminator::CondBranch {
                    cond: v(4),
                    true_label: BlockId(2),
                    false_label: BlockId(3),
                },
            ),
            blk(2, body, Terminator::Branch(BlockId(1))),
            blk(3, vec![], Terminator::Return(None)),
        ];
        let mut globals = FxHashMap::default();
        globals.insert("Y".to_string(), 1024usize);
        let replaced = run_predcom(&mut f, &globals);
        assert_eq!(replaced, 2, "both y[i-1] and y[i-2] loads eliminated");
        let remaining_loads = f.blocks[2]
            .instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Load { .. }))
            .count();
        assert_eq!(remaining_loads, 0, "zero loads left in recurrence body");
    }

    /// Negative control: when `a[i]` is overwritten AFTER being loaded
    /// (`x = a[i-1]; y = a[i]; a[i] = x + y`), `a[i-1]` must be forwarded from
    /// the stored value (`x + y`), NOT from the stale pre-store load `y`.
    #[test]
    fn store_at_next_load_blocks_stale_load_forwarding() {
        let mut f = IrFunction::new("overwrite".to_string(), IrType::Void, vec![], false);
        f.next_value_id = 40;
        let preheader = vec![Instruction::GlobalAddr {
            dest: Value(1),
            name: "A".to_string(),
        }];
        let header = vec![
            Instruction::Phi {
                dest: Value(2),
                ty: IrType::I64,
                incoming: vec![
                    (Operand::Const(IrConst::I64(8)), BlockId(0)),
                    (v(20), BlockId(2)),
                ],
            },
            Instruction::Cmp {
                dest: Value(4),
                op: IrCmpOp::Slt,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(800)),
                ty: IrType::I64,
            },
        ];
        let body = vec![
            Instruction::BinOp {
                dest: Value(10),
                op: IrBinOp::Sub,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(8)),
                ty: IrType::I64,
            },
            gep_i8(11, 1, v(10)),
            load_i64(12, 11), // a[i - 1]
            gep_i8(13, 1, v(2)),
            load_i64(14, 13), // old a[i]
            Instruction::BinOp {
                dest: Value(15),
                op: IrBinOp::Add,
                lhs: v(12),
                rhs: v(14),
                ty: IrType::I64,
            },
            store_i64(13, v(15)), // a[i] = a[i-1] + old a[i]
            Instruction::BinOp {
                dest: Value(20),
                op: IrBinOp::Add,
                lhs: v(2),
                rhs: Operand::Const(IrConst::I64(8)),
                ty: IrType::I64,
            },
        ];
        f.blocks = vec![
            blk(0, preheader, Terminator::Branch(BlockId(1))),
            blk(
                1,
                header,
                Terminator::CondBranch {
                    cond: v(4),
                    true_label: BlockId(2),
                    false_label: BlockId(3),
                },
            ),
            blk(2, body, Terminator::Branch(BlockId(1))),
            blk(3, vec![], Terminator::Return(None)),
        ];
        let mut globals = FxHashMap::default();
        globals.insert("A".to_string(), 1024usize);
        let replaced = run_predcom(&mut f, &globals);
        assert_eq!(replaced, 1, "only a[i-1] forwarded from store");
        // Verify the newly inserted phi carries v(15) (the stored sum), NOT v(14) (old a[i]).
        let phi_backs: Vec<Operand> = f.blocks[1]
            .instructions
            .iter()
            .filter_map(|inst| match inst {
                Instruction::Phi { dest, incoming, .. } if dest.0 != 2 => incoming
                    .iter()
                    .find(|(_, l)| *l == BlockId(2))
                    .map(|(op, _)| op.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(phi_backs, vec![v(15)]);
    }
}
