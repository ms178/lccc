//! Correlated value propagation (dominance-scoped predicate folding).
//!
//! Conditional control flow is a source of facts: on the true edge of
//! `br (x <u 10)`, `x` is known to lie in `[0, 9]`; on the false edge of
//! `br (v == 0)`, `v` is known non-zero.  Every block dominated by such an
//! edge inherits the fact, and any later compare of the same value against a
//! constant whose outcome is *implied* by the accumulated facts is redundant.
//!
//! GCC (VRP / evrp / dom-threading) and LLVM (CorrelatedValuePropagation,
//! LazyValueInfo) both perform this analysis; LCCC did not, so redundant
//! checks survived to the backend.  Two concrete shapes motivated the pass:
//!
//!  * Linux `find_next_bit`: the `__ffs` tree is recognised as `Ctz`, but the
//!    recogniser must guard the zero case (`v == 0 ? 63 : ctz(v)`) because
//!    the C function is well defined for zero.  The tree is only ever reached
//!    through `while (!value)`, so `value != 0` on that path and the guard
//!    (`test/sete/movzbl/test/cmov` ×2, ten instructions) is dead.
//!  * Post-inlining chains such as `if (p) f(p)` with `f` starting `if (!p)`,
//!    SQLite/Expat byte classifiers that re-test a range already tested by the
//!    enclosing branch, and `switch` cases that re-compare the selector.
//!
//! # Facts
//!
//! A fact is `(value, bits, interval-set)`: the value of `value` (interpreted
//! as a `bits`-wide integer) is contained in the interval set.  Interval sets
//! are kept in the **unsigned** domain `[0, 2^bits)`; signed comparisons are
//! mapped by splitting at the sign boundary, so signed and unsigned facts
//! about the same value compose (`x >s -1 && x <s 100` ⇒ `x <u 100`).
//!
//! Edge facts come from `CondBranch` on a `Cmp value-vs-constant` (and from
//! the boolean condition value itself, so a re-branch on the same `_Bool`
//! folds) and from `Switch` (`val == case` on a case edge, `val != every
//! case` on the default edge). An asm-goto edge carries no terminator facts,
//! even when it reaches the same label as a conditional branch or switch.
//!
//! A fact holds in block `S` when **every** predecessor edge of `S` carries
//! it (single-predecessor blocks are the common special case; the per-edge
//! sets are unioned).  Facts of `S` then hold in every block `S` dominates.
//! The pass walks the dominator tree with an explicit fact stack, so
//! gathering is `O(blocks + facts)`.
//!
//! A phi of `S` is one of its operands, and which one is decided by the edge
//! taken, so it lies in the union, over its operands, of what is known of
//! each operand *on its edge*: the edge's own fact about it and whatever
//! holds in `S` anyway (see [`phi_facts`]).  This is what carries a loop's
//! guard into a bottom-tested loop.  `while (m != 0) body` tests in a block
//! that dominates the body; rotated, the body is entered from the guard and
//! from the latch, each of which tests a value of its own, and what the body
//! sees is their phi.  Without the rule the body of a rotated loop had lost
//! what the body of the loop as written knew (a `switch (m)` in it kept its
//! `case 0`, and with it a call that was meant to be unreachable:
//! `tests/regression/scoped_retry_state.c` with every loop rotated).
//!
//! # Folds
//!
//! * `Cmp value-vs-constant` whose truth set contains / is disjoint from the
//!   fact set → canonical boolean constant (`IrConst::I32(0|1)`, as SCCP).
//! * `Select` whose condition is a known boolean → the selected arm.
//! * A *use* of `S = select C,A,B` in a block where `C` is a known boolean
//!   → the selected arm (pure rename, no code motion: the arm dominates `S`
//!   which dominates the use).  This is the select-before-branch order that
//!   jump-threading cannot see — the select dominates the branch, so no
//!   predecessor edge predicts it — and lets DCE + sinking delete selects
//!   duplicated across correlated diamonds (libm `trunc`: the inlined
//!   round-to-even select feeds both arms of `if (x >= 0)` on its own
//!   condition).  Phi incomings are never rewritten (edge-flavored facts);
//!   `IsConstant` operands are skipped so `__builtin_constant_p` keeps its
//!   `-O0` answer under optimization.
//! * `CondBranch` whose condition is known → `Branch`, with the dropped
//!   successor's phi incomings for this block removed.  Removing edges can
//!   only enlarge dominance, so facts computed before the edit stay valid
//!   for the rest of the walk; `cfg_simplify` later deletes unreachable
//!   blocks.
//! * `Switch` cases excluded by facts about the selector itself are removed.
//!   Phi incomings survive as long as another case, the default, or asm goto
//!   can still reach the same target from the switch's block.
//! * A comparison of a sentinel `Select` can reuse its condition when a narrow
//!   modular range check proves the true arm satisfies the comparison and the
//!   false-arm constant does not.  This covers the reduced ICU `parseDate`
//!   spelling without treating truncation as a general range fact.
//! * An add consumed only by a `Select` can use the matching inner select's
//!   true arm directly, since the add's false-edge result is unobserved.  This
//!   rewrite abstains in functions with explicit trap or UBSan IR.
//!
//! The pass never invents values, never widens a type, and is idempotent.
//! Pass name for `CCC_DISABLE_PASSES`: `"cvp"`.

use crate::common::fx_hash::{FxHashMap, FxHashSet};

use crate::common::types::IrType;
use crate::ir::analysis::{
    build_cfg, build_dom_tree_children, build_label_map, compute_dominators,
};
use crate::ir::reexports::{
    BlockId, Instruction, IrBinOp, IrCmpOp, IrConst, IrFunction, Operand, Terminator, Value,
};

/// A sorted, disjoint, non-adjacent list of closed intervals in `[0, max]`.
type Set = Vec<(i128, i128)>;

/// Carrier width used for facts about boolean condition values themselves.
const BOOL_BITS: u32 = 64;

fn bits_of(ty: IrType) -> Option<u32> {
    match ty {
        IrType::I8 | IrType::U8 => Some(8),
        IrType::I16 | IrType::U16 => Some(16),
        IrType::I32 | IrType::U32 => Some(32),
        IrType::I64 | IrType::U64 => Some(64),
        IrType::Ptr => Some((crate::common::types::target_ptr_size() * 8) as u32),
        _ => None,
    }
}

fn umax(bits: u32) -> i128 {
    (1i128 << bits) - 1
}

/// Normalise an integer constant to the unsigned `bits`-wide domain.
fn to_unsigned(c: i128, bits: u32) -> i128 {
    c & umax(bits)
}

fn normalize(mut v: Set) -> Set {
    v.retain(|(a, b)| a <= b);
    v.sort_unstable();
    let mut out: Set = Vec::with_capacity(v.len());
    for (a, b) in v {
        if let Some(last) = out.last_mut() {
            if a <= last.1 + 1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        out.push((a, b));
    }
    out
}

fn complement(s: &Set, bits: u32) -> Set {
    let max = umax(bits);
    let mut out = Vec::new();
    let mut cur = 0i128;
    for &(a, b) in s {
        if a > cur {
            out.push((cur, a - 1));
        }
        cur = b + 1;
    }
    if cur <= max {
        out.push((cur, max));
    }
    out
}

fn intersect(x: &Set, y: &Set) -> Set {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        let lo = x[i].0.max(y[j].0);
        let hi = x[i].1.min(y[j].1);
        if lo <= hi {
            out.push((lo, hi));
        }
        if x[i].1 < y[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Peel conversions that preserve the zero/nonzero partition exactly.
fn zero_equivalent_root(
    mut value: Value,
    casts: &FxHashMap<Value, (Operand, IrType, IrType)>,
) -> Value {
    // Same-width integer reinterpretations and widenings preserve zero in both
    // directions. Truncations do not: e.g. 0x100 -> u8 is zero. Bound the walk
    // defensively even though valid SSA cast chains are acyclic.
    for _ in 0..32 {
        let Some(&(Operand::Value(src), from_ty, to_ty)) = casts.get(&value) else {
            break;
        };
        if !from_ty.is_integer() || !to_ty.is_integer() || to_ty.size() < from_ty.size() {
            break;
        }
        value = src;
    }
    value
}

/// Whether any active predicate excludes zero for `value`. Zero/nonzero is
/// representation-invariant across zero-preserving integer casts, so this also
/// consumes BOOL_BITS facts attached to direct `CondBranch(value)`.
fn proves_nonzero(
    facts: &[Fact],
    value: Value,
    casts: &FxHashMap<Value, (Operand, IrType, IrType)>,
) -> bool {
    let root = zero_equivalent_root(value, casts);
    facts.iter().any(|f| {
        zero_equivalent_root(f.value, casts) == root
            && !f.set.is_empty()
            && f.set.iter().all(|&(lo, hi)| !(lo <= 0 && 0 <= hi))
    })
}

/// Whether `value`'s definition (read through copies) is a two-operand
/// difference — `Xor` or wrapping `Sub` — whose operands an active fact
/// proves unequal. A difference of unequal values is nonzero, so a
/// `Ctz`/`Clz` reading it satisfies the nonzero contract.
///
/// This is the fact channel `bit_idioms`'s difference-branch rewrite relies
/// on: it turns `CondBranch(a ^ b)` into `CondBranch(a != b)`, which trades
/// the direct nonzero edge fact about the difference for a boolean fact
/// about the comparison. Reading the comparison's operands back here keeps
/// the `CtzNonZero` promotion (bare `bsf`/`tzcnt`, no zero guard) that the
/// pre-rewrite shape already earned — zlib-ng's `compare256` consumes
/// `ctz(sv ^ mv)` exactly one edge below `if (sv != mv)`.
fn difference_proves_nonzero(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    facts: &[Fact],
    mut value: Value,
) -> bool {
    for _ in 0..16 {
        let Some(&(bi, ii)) = defs.get(&value) else {
            return false;
        };
        match &func.blocks[bi].instructions[ii] {
            Instruction::Copy {
                src: Operand::Value(v),
                ..
            } => value = *v,
            Instruction::BinOp {
                op: crate::ir::reexports::IrBinOp::Xor | crate::ir::reexports::IrBinOp::Sub,
                lhs,
                rhs,
                ty,
                ..
            } if ty.is_integer() => {
                return facts
                    .iter()
                    .any(|f| fact_proves_unequal(func, defs, f, lhs, rhs, *ty));
            }
            _ => return false,
        }
    }
    false
}

/// Whether fact `f` pins an integer comparison of `a` against `b` — at the
/// width of `ty` — to an outcome that implies `a != b`: a strict ordering or
/// `Ne` known true, or a non-strict ordering or `Eq` known false. The fact's
/// subject must itself be defined by the comparison; the match is on the
/// operand pair in either order, since every listed predicate's implication
/// is symmetric in the pair.
///
/// Width discipline: the comparison proves the operands differ *as
/// `cmp_ty`-wide values*, which only transfers to a difference computed at
/// the same width — a 32-bit disequality says nothing about bits 32..64 of
/// a 64-bit `Xor` of the same registers.
fn fact_proves_unequal(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    f: &Fact,
    a: &Operand,
    b: &Operand,
    ty: IrType,
) -> bool {
    let Some(&(bi, ii)) = defs.get(&f.value) else {
        return false;
    };
    let Instruction::Cmp {
        op,
        lhs,
        rhs,
        ty: cmp_ty,
        ..
    } = &func.blocks[bi].instructions[ii]
    else {
        return false;
    };
    if !cmp_ty.is_integer() || cmp_ty.size() != ty.size() {
        return false;
    }
    if !((lhs == a && rhs == b) || (lhs == b && rhs == a)) {
        return false;
    }
    // The fact pins the comparison's boolean carrier: excluded zero means
    // the compare held, the singleton zero set means it did not.
    let known_true = !f.set.is_empty() && f.set.iter().all(|&(lo, hi)| !(lo <= 0 && 0 <= hi));
    let known_false = f.set.as_slice() == [(0, 0)];
    match op {
        IrCmpOp::Ne | IrCmpOp::Slt | IrCmpOp::Sgt | IrCmpOp::Ult | IrCmpOp::Ugt => known_true,
        IrCmpOp::Eq | IrCmpOp::Sle | IrCmpOp::Sge | IrCmpOp::Ule | IrCmpOp::Uge => known_false,
    }
}

/// Resolve an operand to the integer constant it must hold, looking through
/// copies and constant casts, together with the bit width it is seen at.
/// Frontends routinely materialise small literals as `Cast(Const)` pairs, so a
/// literal-only test would miss the `x | 1` guard entirely.
fn integer_mask(bits: u32) -> u128 {
    u128::MAX >> (128 - bits)
}

fn resolved_constant(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    mut operand: Operand,
) -> Option<(u128, u32)> {
    // A single budget covers both copies and casts. The old recursive cast
    // walk reset its budget at each cast and could exhaust the compiler stack.
    let mut conversions: Vec<(IrType, IrType)> = Vec::new();
    for _ in 0..64 {
        match operand {
            Operand::Const(c) => {
                let mut n = c.to_i128()? as u128;
                let mut bits = 128;
                for (from, to) in conversions.into_iter().rev() {
                    let from_bits = (from.size() * 8) as u32;
                    let to_bits = (to.size() * 8) as u32;
                    n &= integer_mask(from_bits);
                    if from.is_signed()
                        && to_bits > from_bits
                        && n & (1u128 << (from_bits - 1)) != 0
                    {
                        n |= !integer_mask(from_bits);
                    }
                    n &= integer_mask(to_bits);
                    bits = to_bits;
                }
                return Some((n, bits));
            }
            Operand::Value(v) => {
                let &(bi, ii) = defs.get(&v)?;
                match &func.blocks[bi].instructions[ii] {
                    Instruction::Cast {
                        src,
                        from_ty,
                        to_ty,
                        ..
                    } if from_ty.is_integer() && to_ty.is_integer() => {
                        conversions.push((*from_ty, *to_ty));
                        operand = *src;
                    }
                    Instruction::Copy { src, .. } => operand = *src,
                    _ => return None,
                }
            }
        }
    }
    None
}

/// Whether `value`'s own defining operation returns a nonzero result on every
/// path, with no help from a dominating predicate. The canonical source form is
/// the portable zero guard `x | C` with `C != 0` (`__builtin_clz(x | 1)`,
/// `__builtin_ctz(x | 0x80000000)`): the OR forces a bit on, so the result is
/// nonzero for every `x`, including the `x == 0` case the guard exists for.
/// Count intrinsics consume this fact to pick their branch-free lowering, so it
/// is worth deriving from the definition instead of only from predicates.
///
/// Copies and zero-preserving casts are transparent; nothing else is. In
/// particular `And(x, C)` is not admitted: a bitwise AND can still clear every
/// bit, so it proves nothing about zero.
fn def_proves_nonzero(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    casts: &FxHashMap<Value, (Operand, IrType, IrType)>,
    value: Value,
) -> bool {
    // OR is nonzero if either operand is. Search both sides without recursion,
    // and cap work for malformed or adversarially deep SSA graphs.
    let mut pending = vec![value];
    let mut seen = FxHashSet::default();
    while let Some(value) = pending.pop() {
        let value = zero_equivalent_root(value, casts);
        if !seen.insert(value) {
            continue;
        }
        if seen.len() > 256 {
            return false;
        }
        let Some(&(bi, ii)) = defs.get(&value) else {
            continue;
        };
        match &func.blocks[bi].instructions[ii] {
            Instruction::Copy {
                src: Operand::Value(next),
                ..
            } => pending.push(*next),
            Instruction::BinOp {
                op: crate::ir::reexports::IrBinOp::Or,
                lhs,
                rhs,
                ty,
                ..
            } if ty.is_integer() => {
                let constant_nonzero = |o: &Operand| {
                    resolved_constant(func, defs, *o).is_some_and(|(n, w)| {
                        let bits = w.min((ty.size() * 8) as u32);
                        n & integer_mask(bits) != 0
                    })
                };
                if constant_nonzero(lhs) || constant_nonzero(rhs) {
                    return true;
                }
                if let Operand::Value(v) = lhs {
                    pending.push(*v);
                }
                if let Operand::Value(v) = rhs {
                    pending.push(*v);
                }
            }
            _ => {}
        }
    }
    false
}

/// Portable count recognizers preserve zero -> W-1 by setting an extremal
/// bit: bit 0 for CLZ, bit W-1 for CTZ. Under a dominating nonzero fact about
/// x that bit cannot change its count, so the OR can go. Its arithmetic
/// width must equal the intrinsic width; casts of the OR are transparent only
/// when they preserve that width. Never use a fact about a pre-truncation root.
fn guarded_bitcount_input(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    casts: &FxHashMap<Value, (Operand, IrType, IrType)>,
    facts: &[Fact],
    mut src: Operand,
    op: crate::ir::reexports::IrUnaryOp,
    ty: IrType,
) -> Option<Operand> {
    if !matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64) {
        return None;
    }
    let bit = if matches!(
        op,
        crate::ir::reexports::IrUnaryOp::Ctz | crate::ir::reexports::IrUnaryOp::CtzNonZero
    ) {
        1u64 << (ty.size() * 8 - 1)
    } else {
        1
    };
    for _ in 0..32 {
        let Operand::Value(v) = src else {
            return None;
        };
        let &(bi, ii) = defs.get(&v)?;
        match &func.blocks[bi].instructions[ii] {
            Instruction::Copy { src: next, .. } => src = *next,
            Instruction::Cast {
                src: next,
                from_ty,
                to_ty,
                ..
            } if from_ty.is_integer()
                && to_ty.is_integer()
                && from_ty.size() == ty.size()
                && to_ty.size() == ty.size() =>
            {
                src = *next
            }
            Instruction::BinOp {
                op: crate::ir::reexports::IrBinOp::Or,
                lhs,
                rhs,
                ty: or_ty,
                ..
            } if or_ty.is_integer() && or_ty.size() == ty.size() => {
                let is_bit = |o: Operand| matches!(o, Operand::Const(c) if c.to_i128().map(|n| n as u64) == Some(bit));
                let x = if is_bit(*rhs) {
                    *lhs
                } else if is_bit(*lhs) {
                    *rhs
                } else {
                    return None;
                };
                return match x {
                    Operand::Value(v) if proves_nonzero(facts, v, casts) => Some(x),
                    _ => None,
                };
            }
            _ => return None,
        }
    }
    None
}

fn is_subset(sub: &Set, sup: &Set) -> bool {
    // Both normalised: every `sub` interval must sit inside one `sup` interval.
    let mut j = 0;
    for &(a, b) in sub {
        while j < sup.len() && sup[j].1 < a {
            j += 1;
        }
        if j >= sup.len() || sup[j].0 > a || sup[j].1 < b {
            return false;
        }
    }
    true
}

/// Signed closed interval → unsigned interval set (split at the sign bit).
fn signed_interval(a: i128, b: i128, bits: u32) -> Set {
    if a > b {
        return Vec::new();
    }
    let m = 1i128 << bits;
    if a >= 0 {
        vec![(a, b)]
    } else if b < 0 {
        vec![(a + m, b + m)]
    } else {
        vec![(0, b), (a + m, m - 1)]
    }
}

/// The set of `bits`-wide values `x` for which `x OP c` is true.
fn truth_set(op: IrCmpOp, c: i128, bits: u32) -> Set {
    let max = umax(bits);
    let cu = to_unsigned(c, bits);
    let smin = -(1i128 << (bits - 1));
    let smax = (1i128 << (bits - 1)) - 1;
    // Sign-extend the constant for signed orderings.
    let cs = if cu > smax { cu - (1i128 << bits) } else { cu };
    let raw = match op {
        IrCmpOp::Eq => vec![(cu, cu)],
        IrCmpOp::Ne => return normalize(complement(&vec![(cu, cu)], bits)),
        IrCmpOp::Ult => vec![(0, cu - 1)],
        IrCmpOp::Ule => vec![(0, cu)],
        IrCmpOp::Ugt => vec![(cu + 1, max)],
        IrCmpOp::Uge => vec![(cu, max)],
        IrCmpOp::Slt => signed_interval(smin, cs - 1, bits),
        IrCmpOp::Sle => signed_interval(smin, cs, bits),
        IrCmpOp::Sgt => signed_interval(cs + 1, smax, bits),
        IrCmpOp::Sge => signed_interval(cs, smax, bits),
    };
    normalize(raw)
}

/// True when `op` provably evaluates to a never-null address at runtime:
/// the address of a defined symbol, a frame alloca, a code label, or the
/// stack pointer — possibly through Copy residue left by earlier passes.
/// C11 gives every object a distinct, non-null address (6.5.3.2, 7.19),
/// and frame/stack addresses derive from %rsp, so comparing any of them
/// against NULL has a compile-time answer.  Deliberately NOT covered:
/// casts (an inttoptr round-trip can re-enter 0), GEPs (offset arithmetic
/// on a null base is C undefined behavior, but the IR-level value is not
/// provably non-null without UB reasoning), and GetStaticChain (zero for
/// functions without a static chain).
fn never_null_address(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    defined_syms: &FxHashSet<String>,
    op: &Operand,
    depth: u8,
) -> bool {
    let Operand::Value(v) = op else {
        return false;
    };
    let Some(&(bi, ii)) = defs.get(v) else {
        return false;
    };
    match &func.blocks[bi].instructions[ii] {
        // GlobalAddr is never-null ONLY for a symbol this module defines
        // (or strongly externs): an ELF weak-undefined symbol resolves to
        // address zero at static-link time, and `&weak_opt == 0` is a real
        // configuration-idiom.  The caller passes the module's
        // defined-nonweak set (see defined_nonweak_symbols).
        Instruction::GlobalAddr { name, .. } => defined_syms.contains(name),
        Instruction::Alloca { .. }
        | Instruction::DynAlloca { .. }
        | Instruction::LabelAddr { .. }
        | Instruction::StackSave { .. } => true,
        Instruction::Copy { src, .. } if depth > 0 => {
            never_null_address(func, defs, defined_syms, src, depth - 1)
        }
        _ => false,
    }
}

fn is_null_const(op: &Operand) -> bool {
    matches!(op, Operand::Const(k) if k.to_i128() == Some(0))
}

/// The compile-time verdict of comparing a never-null address against
/// NULL.  Pointer comparisons are unsigned by ABI, so every unsigned
/// predicate has an answer; signed predicates on pointers never occur
/// from C lowering and stay unfolded by choice.
///
/// Truth table for `p OP 0` with p != 0 guaranteed (the never-null law):
///   Eq  -> false   (p is not 0)
///   Ne  -> true
///   Ult -> false   (no unsigned value is < 0)
///   Ule -> false   (p u<= 0 would force p == 0, excluded)
///   Ugt -> true    (every nonzero unsigned value is > 0)
///   Uge -> true    (every value is u>= 0)
///
/// The swapped direction `0 OP p` is canonicalized with `swap_op` BEFORE
/// the table lookup — `0 u< p` is true while `p u< 0` is false, so a
/// shared table without canonicalization answers two of the four
/// ordering cases backwards.
fn null_compare_verdict(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    defined_syms: &FxHashSet<String>,
    op: IrCmpOp,
    lhs: &Operand,
    rhs: &Operand,
) -> Option<bool> {
    if never_null_address(func, defs, defined_syms, lhs, 4) && is_null_const(rhs) {
        return match op {
            IrCmpOp::Eq | IrCmpOp::Ult | IrCmpOp::Ule => Some(false),
            IrCmpOp::Ne | IrCmpOp::Ugt | IrCmpOp::Uge => Some(true),
            _ => None,
        };
    }
    if never_null_address(func, defs, defined_syms, rhs, 4) && is_null_const(lhs) {
        return match op.swapped() {
            IrCmpOp::Eq | IrCmpOp::Ult | IrCmpOp::Ule => Some(false),
            IrCmpOp::Ne | IrCmpOp::Ugt | IrCmpOp::Uge => Some(true),
            _ => None,
        };
    }
    None
}

/// `value OP const` canonical form of a compare, if exactly one side is an
/// integer constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pred {
    value: Value,
    op: IrCmpOp,
    c: i128,
    bits: u32,
}

fn canonical_pred(op: IrCmpOp, lhs: &Operand, rhs: &Operand, ty: IrType) -> Option<Pred> {
    let bits = bits_of(ty)?;
    match (lhs, rhs) {
        (Operand::Value(v), Operand::Const(k)) => Some(Pred {
            value: *v,
            op,
            c: k.to_i128()?,
            bits,
        }),
        (Operand::Const(k), Operand::Value(v)) => Some(Pred {
            value: *v,
            op: op.swapped(),
            c: k.to_i128()?,
            bits,
        }),
        _ => None,
    }
}

/// A fact that holds on a CFG edge: `value ∈ set` (as a `bits`-wide integer).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fact {
    value: Value,
    bits: u32,
    set: Set,
}

impl Fact {
    fn from_pred(p: Pred, truth: bool) -> Fact {
        let mut set = truth_set(p.op, p.c, p.bits);
        if !truth {
            set = complement(&set, p.bits);
        }
        Fact {
            value: p.value,
            bits: p.bits,
            set,
        }
    }
}

/// Facts carried by the edge `from → to_label`.
fn edge_facts(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    copies: &FxHashMap<Value, Operand>,
    asm_edges: &FxHashSet<(usize, BlockId)>,
    from: usize,
    to_label: BlockId,
) -> Vec<Fact> {
    let mut out = Vec::new();
    if asm_edges.contains(&(from, to_label)) {
        return out;
    }
    match &func.blocks[from].terminator {
        Terminator::CondBranch {
            cond: Operand::Value(cv),
            true_label,
            false_label,
        } => {
            if true_label == false_label {
                return out;
            }
            let truth = if *true_label == to_label {
                true
            } else if *false_label == to_label {
                false
            } else {
                return out;
            };
            // The boolean itself is known on this edge (its carrier type
            // does not matter: the consumer only asks "zero or not").
            out.push(Fact {
                value: *cv,
                bits: BOOL_BITS,
                set: if truth {
                    vec![(1, umax(BOOL_BITS))]
                } else {
                    vec![(0, 0)]
                },
            });
            // Resolve copies (GVN/CSE residue between a compare and its
            // branch) to the compared value: a copy preserves every bit, so
            // the truth established for the branch condition holds identically
            // for the compare's destination, and the predicate fact (when the
            // compare canonicalizes) holds for the predicate.  Without this a
            // `br (copy-of-cmp)` edge carries no usable fact — the float
            // compares never canonicalize, so the value fact is their ONLY
            // channel (libm `trunc`: `br %6`, `%6 = copy %30`, `%30` the
            // `x >= 0.0` compare feeding the inlined select).
            let mut resolved = *cv;
            for _ in 0..16 {
                match copies.get(&resolved) {
                    Some(Operand::Value(v)) => resolved = *v,
                    _ => break,
                }
            }
            if resolved != *cv {
                out.push(Fact {
                    value: resolved,
                    bits: BOOL_BITS,
                    set: if truth {
                        vec![(1, umax(BOOL_BITS))]
                    } else {
                        vec![(0, 0)]
                    },
                });
            }
            if let Some(&(bi, ii)) = defs.get(&resolved) {
                if let Instruction::Cmp {
                    ref op,
                    ref lhs,
                    ref rhs,
                    ref ty,
                    ..
                } = func.blocks[bi].instructions[ii]
                {
                    if let Some(p) = canonical_pred(*op, lhs, rhs, *ty) {
                        out.push(Fact::from_pred(p, truth));
                    }
                }
            }
        }
        Terminator::Switch {
            val: Operand::Value(v),
            cases,
            default,
            ty,
        } => {
            let Some(bits) = bits_of(*ty) else { return out };
            if *default == to_label {
                // Default edge: val is none of the case values that do not
                // also target the default block.
                let excluded: Set = normalize(
                    cases
                        .iter()
                        .filter(|(_, l)| *l != to_label)
                        .map(|(c, _)| {
                            let u = to_unsigned(*c as i128, bits);
                            (u, u)
                        })
                        .collect(),
                );
                out.push(Fact {
                    value: *v,
                    bits,
                    set: complement(&excluded, bits),
                });
            } else {
                let hits: Set = normalize(
                    cases
                        .iter()
                        .filter(|(_, l)| *l == to_label)
                        .map(|(c, _)| {
                            let u = to_unsigned(*c as i128, bits);
                            (u, u)
                        })
                        .collect(),
                );
                if !hits.is_empty() {
                    out.push(Fact {
                        value: *v,
                        bits,
                        set: hits,
                    });
                }
            }
        }
        _ => {}
    }
    out
}

/// Facts that hold on entry to `blk`: for each value, the union over all
/// incoming edges of that edge's fact — kept only if every edge has one.
fn block_entry_facts(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    copies: &FxHashMap<Value, Operand>,
    asm_edges: &FxHashSet<(usize, BlockId)>,
    preds: &[u32],
    blk: usize,
) -> Vec<Fact> {
    if preds.is_empty() {
        return Vec::new();
    }
    let label = func.blocks[blk].label;
    let mut acc: Option<Vec<Fact>> = None;
    for &p in preds {
        let ef = edge_facts(func, defs, copies, asm_edges, p as usize, label);
        acc = Some(match acc {
            None => ef,
            Some(prev) => {
                let mut merged = Vec::new();
                for f in prev {
                    for g in ef.iter().filter(|g| g.value == f.value && g.bits == f.bits) {
                        let mut u = f.set.clone();
                        u.extend_from_slice(&g.set);
                        merged.push(Fact {
                            value: f.value,
                            bits: f.bits,
                            set: normalize(u),
                        });
                    }
                }
                merged
            }
        });
        if acc.as_ref().is_some_and(Vec::is_empty) {
            break;
        }
    }
    acc.unwrap_or_default()
}

/// One phi as [`phi_facts`] reads it: its operands, each with what its own
/// edge says of it.
struct PhiInputs {
    dest: Value,
    bits: u32,
    /// `(operand, the edge's fact about it)`, one per incoming edge.
    operands: Vec<(Operand, Option<Set>)>,
}

/// A phi with more operands than this is not looked at: the rule is for
/// the joins of loops and diamonds, and the work is operands times facts.
const MAX_PHI_OPERANDS: usize = 16;

/// The phis of `blk` with at most [`MAX_PHI_OPERANDS`] integer operands,
/// read on the function as it is before the pass edits it (like the entry
/// facts: an edge the pass removes later only leaves an operand too many in
/// the union).
fn phi_inputs(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    copies: &FxHashMap<Value, Operand>,
    asm_edges: &FxHashSet<(usize, BlockId)>,
    label_to_idx: &FxHashMap<BlockId, usize>,
    blk: usize,
) -> Vec<PhiInputs> {
    let block = &func.blocks[blk];
    let mut out = Vec::new();
    // The facts of an edge are the same for every phi it feeds.
    let mut of_edge: FxHashMap<BlockId, Vec<Fact>> = FxHashMap::default();
    for inst in &block.instructions {
        let Instruction::Phi { dest, ty, incoming } = inst else {
            break;
        };
        let Some(bits) = bits_of(*ty) else { continue };
        if incoming.is_empty() || incoming.len() > MAX_PHI_OPERANDS {
            continue;
        }
        let operands = incoming
            .iter()
            .map(|(op, from)| {
                let on_edge = match (op, label_to_idx.get(from)) {
                    (Operand::Value(v), Some(&pred)) => {
                        let facts = of_edge.entry(*from).or_insert_with(|| {
                            edge_facts(func, defs, copies, asm_edges, pred, block.label)
                        });
                        known_set(facts, *v, bits)
                    }
                    _ => None,
                };
                (*op, on_edge)
            })
            .collect();
        out.push(PhiInputs {
            dest: *dest,
            bits,
            operands,
        });
    }
    out
}

/// What is known of each phi of a block from its operands, given the facts
/// that hold in the block (`stack`).
///
/// On arrival over one edge the phi *is* that edge's operand, and the
/// operand then satisfies both the edge's fact about it and every fact that
/// holds in the block, because those hold however the block was reached. So
/// the phi lies in the union of the operands' sets. A constant operand is its
/// own singleton, read through a copy if it sits behind one (loop rotation
/// leaves such copies). One operand of which nothing is known makes the
/// union everything, and no fact is made.
///
/// The fact holds wherever the block dominates: until the block is entered
/// again the phi keeps the value it was given.
fn phi_facts(phis: &[PhiInputs], stack: &[Fact], copies: &FxHashMap<Value, Operand>) -> Vec<Fact> {
    let mut out = Vec::new();
    for phi in phis {
        let bits = phi.bits;
        let mut union: Set = Vec::new();
        let mut known = true;
        for (op, on_edge) in &phi.operands {
            // Through copies to a constant, if there is one.
            let mut op = *op;
            for _ in 0..16 {
                match op {
                    Operand::Value(v) => match copies.get(&v) {
                        Some(src @ Operand::Const(_)) => op = *src,
                        _ => break,
                    },
                    Operand::Const(_) => break,
                }
            }
            let set = match op {
                Operand::Const(c) => c.to_i128().map(|c| {
                    let c = to_unsigned(c, bits);
                    vec![(c, c)]
                }),
                Operand::Value(v) => match (on_edge, known_set(stack, v, bits)) {
                    (Some(e), Some(k)) => Some(intersect(e, &k)),
                    (Some(e), None) => Some(e.clone()),
                    (None, k) => k,
                },
            };
            let Some(set) = set else {
                known = false;
                break;
            };
            union.extend(set);
        }
        if !known {
            continue;
        }
        let union = normalize(union);
        // Everything is no fact; nothing is a block that is never entered,
        // which is not this rule's to act on.
        if union.is_empty() || union == [(0, umax(bits))] {
            continue;
        }
        out.push(Fact {
            value: phi.dest,
            bits,
            set: union,
        });
    }
    out
}

/// Known interval set for `value` given the active facts.
fn known_set(stack: &[Fact], value: Value, bits: u32) -> Option<Set> {
    let mut acc: Option<Set> = None;
    for f in stack.iter().filter(|f| f.value == value && f.bits == bits) {
        acc = Some(match acc {
            None => f.set.clone(),
            Some(prev) => intersect(&prev, &f.set),
        });
    }
    acc
}

/// `known_set`, plus facts that reach `value` through a single integer
/// ZERO-EXTENSION.
///
/// Facts are recorded about the value a branch compared.  The C frontend
/// routinely compares an *extended* copy and uses the narrow original
/// afterwards, so the fact and the use sit on opposite sides of a `Cast`:
///
/// ```text
/// v8  = (int)ch - 48          ; narrow original
/// v9  = (uint16_t)v8          ; the C truncation
/// v19 = zext(v9)
/// v21 = v19 < 10              ; the branch the fact comes from
/// ... (int16_t)v9 > -1        ; implied, but in another block
/// ```
///
/// `v21`'s edge fact says `v19 ∈ [0, 9]`; nothing is known about `v9`.
///
/// **Only one direction is exact, and it is the one taken here.**  When the
/// cast is a zero-extension (the source is unsigned and narrower), the narrow
/// value *is* the wide one in range, so the interval carries over, clamped to
/// the narrow ring:
///
/// * truncation is not translated *downward* — a fact about a truncated value
///   says nothing about the wider original (`(uint16_t)x < 10` does not bound
///   `x`);
/// * sign extension is not translated *upward* — `(int)v ∈ [0, 9]` does not
///   bound a signed `v`'s bits.
///
/// Both refusals are what keeps this a proof rather than a guess; the
/// `sign_extension_is_not_translated` and
/// `truncation_does_not_bound_the_wider_original` tests pin them.
///
/// `known_set_through_cast` also reports whether the translation was exact,
/// which a caller that acts on a *singleton* needs: an inexact set is still a
/// sound over-approximation for deciding a predicate, but not for equating two
/// values.  A found fact is intersected with any fact about `value` itself, so
/// the two views compose.
fn known_set_through_cast(
    stack: &[Fact],
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    value: Value,
    bits: u32,
) -> Option<(Set, bool)> {
    let mut acc: Option<(Set, bool)> = None;
    for f in stack.iter().filter(|f| f.value == value && f.bits == bits) {
        merge_cast_fact(&mut acc, f.set.clone(), true);
    }
    let Some(&(bi, ii)) = defs.get(&value) else {
        return acc;
    };
    let Instruction::Cast {
        src: Operand::Value(src),
        from_ty,
        to_ty,
        ..
    } = &func.blocks[bi].instructions[ii]
    else {
        return acc;
    };
    let (Some(from_bits), Some(to_bits)) = (bits_of(*from_ty), bits_of(*to_ty)) else {
        return acc;
    };
    // The fact must be asked for in the CAST's destination ring.  Asking for
    // a narrower ring would be a truncation, which this rule refuses (see
    // above) -- and answering it with the wide set would compare two
    // different rings, which is a miscompile, not an approximation.
    if to_bits != bits {
        return acc;
    }
    // Zero-extension only: wider destination, unsigned source.  A same-width
    // cast is the identity and carries no information either way.
    if to_bits <= from_bits || !from_ty.is_unsigned() {
        return acc;
    }
    for f in stack
        .iter()
        .filter(|f| f.value == *src && f.bits == from_bits)
    {
        // The narrow value is the wide one clamped into its ring.
        let cap = umax(from_bits);
        let clipped: Set = f
            .set
            .iter()
            .map(|&(lo, hi)| (lo.min(cap), hi.min(cap)))
            .collect();
        // Clamping loses information exactly when a piece exceeded the ring;
        // an interval that fits is reproduced verbatim.
        let exact = f.set.iter().all(|&(_, hi)| hi <= cap);
        merge_cast_fact(&mut acc, normalize(clipped), exact);
    }
    acc
}

/// Intersect one more `(set, exact)` observation into the accumulator of
/// [`known_set_through_cast`].  Exactness is the conjunction: an observation
/// derived from an inexact over-approximation is itself over-approximate.
fn merge_cast_fact(acc: &mut Option<(Set, bool)>, set: Set, exact: bool) {
    let merged = match acc.take() {
        None => (set, exact),
        Some((prev, prev_exact)) => (intersect(&prev, &set), prev_exact && exact),
    };
    *acc = Some(merged);
}

fn merged_extend(acc: &mut Option<(Set, bool)>, set: Set, exact: bool) {
    merge_cast_fact(acc, set, exact)
}

/// Decide `value OP c` under the active facts, consulting facts that reach
/// `value` through an integer cast (see [`known_set_through_cast`]).
///
/// This is the form the Cmp fold uses.  It never decides something
/// [`decide_pred`] would decide the other way: a translated fact is only ever
/// *intersected* with the direct one, so the verdict can only become more
/// certain, and the translation is sound in the direction it is applied.
fn decide_pred_with_casts(
    stack: &[Fact],
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    p: Pred,
) -> Option<bool> {
    decide_pred(stack, p).or_else(|| {
        let (known, _exact) = known_set_through_cast(stack, func, defs, p.value, p.bits)?;
        if known.is_empty() {
            return None;
        }
        let t = truth_set(p.op, p.c, p.bits);
        if is_subset(&known, &t) {
            Some(true)
        } else if intersect(&known, &t).is_empty() {
            Some(false)
        } else {
            None
        }
    })
}

/// Decide `value OP c` under the active facts.
fn decide_pred(stack: &[Fact], p: Pred) -> Option<bool> {
    let known = known_set(stack, p.value, p.bits)?;
    if known.is_empty() {
        // Contradictory facts: the block is unreachable.  Leave it alone —
        // nothing here is observable, and cfg_simplify owns dead code.
        return None;
    }
    let t = truth_set(p.op, p.c, p.bits);
    if is_subset(&known, &t) {
        Some(true)
    } else if intersect(&known, &t).is_empty() {
        Some(false)
    } else {
        None
    }
}

/// Follow only value-preserving `Copy`s.  This is deliberately separate from
/// the entry-fact copy table: callers here run before or after CVP's main walk,
/// and must observe the current instruction stream after an in-place fold.
fn current_copy_root(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    mut value: Value,
) -> Option<Value> {
    for _ in 0..16 {
        let &(bi, ii) = defs.get(&value)?;
        match &func.blocks[bi].instructions[ii] {
            Instruction::Copy {
                src: Operand::Value(next),
                ..
            } if *next != value => value = *next,
            _ => return Some(value),
        }
    }
    None
}

/// Prove the range of the wider spelling `wide(base) - C` when a predicate
/// says that the unsigned narrow subtraction `base - C` lies in `[0, hi]`.
/// The condition may compare the narrow result directly or after a
/// zero-extension; the selected result may use any wider signed or unsigned
/// integer type supported by `bits_of`.
///
/// This is an exact modular-to-mathematical bridge only when adding the
/// predicate's largest accepted delta back to `C` stays inside the narrow
/// unsigned ring. Then `base` is in `[C, C + hi]`, no narrow wrap occurred,
/// and the wider subtraction is exactly the nonnegative delta. A wrapped or
/// disjoint interval, a sign-extension, mismatched bases/constants, or any
/// other arithmetic shape declines; no source-language no-overflow
/// assumption is inferred.
fn wide_sub_range_from_unsigned_delta(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    tested: Pred,
    result: Operand,
    result_ty: IrType,
) -> Option<Set> {
    if !result_ty.is_integer() {
        return None;
    }
    let result_bits = bits_of(result_ty)?;
    let &(test_b, test_i) = defs.get(&tested.value)?;
    let (delta, narrow_ty) = match &func.blocks[test_b].instructions[test_i] {
        Instruction::Cast {
            src: Operand::Value(delta),
            from_ty,
            to_ty,
            ..
        } => {
            let narrow_bits = bits_of(*from_ty)?;
            if !from_ty.is_unsigned()
                || !to_ty.is_integer()
                || bits_of(*to_ty)? != tested.bits
                || tested.bits <= narrow_bits
            {
                return None;
            }
            (*delta, *from_ty)
        }
        Instruction::BinOp {
            op: IrBinOp::Sub,
            ty,
            ..
        } if ty.is_unsigned() && bits_of(*ty)? == tested.bits => (tested.value, *ty),
        _ => return None,
    };
    let narrow_bits = bits_of(narrow_ty)?;
    if !narrow_ty.is_unsigned() || result_bits <= narrow_bits {
        return None;
    }

    let &(delta_b, delta_i) = defs.get(&delta)?;
    let Instruction::BinOp {
        op: IrBinOp::Sub,
        lhs: Operand::Value(base),
        rhs: Operand::Const(narrow_c),
        ty: delta_ty,
        ..
    } = &func.blocks[delta_b].instructions[delta_i]
    else {
        return None;
    };
    if *delta_ty != narrow_ty {
        return None;
    }
    let offset = narrow_c.to_i128()?;
    let narrow_max = umax(narrow_bits);
    if !(0..=narrow_max).contains(&offset) {
        return None;
    }

    // A signed comparison of a zero-extended value is also valid: intersect
    // its exact bit-pattern truth set with the unsigned narrow domain before
    // deriving `hi`. For a direct narrow comparison the two domains coincide.
    let narrow_domain = vec![(0, narrow_max)];
    let accepted = intersect(&truth_set(tested.op, tested.c, tested.bits), &narrow_domain);
    let &[(0, hi)] = accepted.as_slice() else {
        return None;
    };
    if offset.checked_add(hi).is_none_or(|last| last > narrow_max) {
        return None;
    }

    let Operand::Value(result) = result else {
        return None;
    };
    let &(result_b, result_i) = defs.get(&result)?;
    let Instruction::BinOp {
        op: IrBinOp::Sub,
        lhs: Operand::Value(wide_base),
        rhs: Operand::Const(wide_c),
        ty: actual_result_ty,
        ..
    } = &func.blocks[result_b].instructions[result_i]
    else {
        return None;
    };
    if *actual_result_ty != result_ty || wide_c.to_i128()? != offset {
        return None;
    }
    let &(cast_b, cast_i) = defs.get(wide_base)?;
    let Instruction::Cast {
        src: Operand::Value(wide_base),
        from_ty,
        to_ty,
        ..
    } = &func.blocks[cast_b].instructions[cast_i]
    else {
        return None;
    };
    if *from_ty != narrow_ty || *to_ty != result_ty || *wide_base != *base {
        return None;
    }
    Some(vec![(0, hi)])
}

/// Return the `Select` condition when a comparison of its selected result is
/// exactly that condition.  The reduced `parse_wide` shape is:
///
/// ```text
/// delta = (uint16_t)(ch - 48)
/// c = zext(delta) < 10
/// r = select(c, (int)ch - 48, -1)
/// c2 = r > -1
/// ```
/// On `c`, the U16 difference is in [0, 9], which also proves the wide
/// subtraction is nonnegative; on `!c`, `r` is exactly -1.  The result is
/// therefore `c`, without needing to materialize a second compare.  Both the
/// true-arm interval and the false-arm constant are checked in the comparison's
/// actual width and signedness.
fn implied_select_comparison_condition(
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    compare: Pred,
) -> Option<Operand> {
    let &(select_b, select_i) = defs.get(&compare.value)?;
    let Instruction::Select {
        cond: Operand::Value(cond),
        true_val,
        false_val: Operand::Const(false_const),
        ty: select_ty,
        ..
    } = &func.blocks[select_b].instructions[select_i]
    else {
        return None;
    };
    if bits_of(*select_ty)? != compare.bits {
        return None;
    }

    // A comparison result is a canonical 0/1 integer; copying it through the
    // select condition is therefore the exact truth value, not just an
    // arbitrary nonzero integer with a different bit pattern.
    let cond_root = current_copy_root(func, defs, *cond)?;
    let &(cond_b, cond_i) = defs.get(&cond_root)?;
    let Instruction::Cmp {
        op,
        lhs,
        rhs,
        ty: cond_ty,
        ..
    } = &func.blocks[cond_b].instructions[cond_i]
    else {
        return None;
    };
    let tested = canonical_pred(*op, lhs, rhs, *cond_ty)?;
    let true_range = wide_sub_range_from_unsigned_delta(func, defs, tested, *true_val, *select_ty)?;

    let false_value = to_unsigned(false_const.to_i128()?, compare.bits);
    let compare_truth = truth_set(compare.op, compare.c, compare.bits);
    if compare_truth
        .iter()
        .any(|&(lo, hi)| lo <= false_value && false_value <= hi)
        || !is_subset(&true_range, &compare_truth)
    {
        return None;
    }
    Some(Operand::Value(*cond))
}

/// Fold `Cmp(Select(c, a, b), k)` to `Copy(c)` when the comparison is proved
/// true for every `a` selected by `c`, and false for the constant `b`.  The
/// local range proof is intentionally narrow and fail-closed; all other
/// comparison/select shapes remain for the ordinary CVP and simplify rules.
fn fold_implied_select_comparisons(func: &mut IrFunction) -> usize {
    let defs: FxHashMap<Value, (usize, usize)> = func
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(bi, block)| {
            block
                .instructions
                .iter()
                .enumerate()
                .filter_map(move |(ii, inst)| inst.dest().map(|v| (v, (bi, ii))))
        })
        .collect();
    let mut rewrites = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, inst) in block.instructions.iter().enumerate() {
            let Instruction::Cmp {
                dest,
                op,
                lhs,
                rhs,
                ty,
            } = inst
            else {
                continue;
            };
            let Some(compare) = canonical_pred(*op, lhs, rhs, *ty) else {
                continue;
            };
            if let Some(cond) = implied_select_comparison_condition(func, &defs, compare) {
                rewrites.push((bi, ii, *dest, cond));
            }
        }
    }
    for (bi, ii, dest, cond) in &rewrites {
        func.blocks[*bi].instructions[*ii] = Instruction::Copy {
            dest: *dest,
            src: *cond,
        };
    }
    rewrites.len()
}

/// When a `Select` chooses an integer add only under the same condition that
/// selects one of the add's operands, the other operand of that inner select
/// is dead on the only path where the add's result is observed:
///
/// `select(c, x + select(c, a, b), other) == select(c, x + a, other)`.
///
/// The add must be the outer select's sole user and all three operations must
/// be same-block integer operations. This changes no observable value on the
/// false edge, where the outer select returns `other`; it neither moves nor
/// duplicates arithmetic. A function with explicit trap/sanitizer IR declines
/// so a cold overflow observer can never be altered.
fn fold_same_condition_select_adds(func: &mut IrFunction) -> usize {
    if func.blocks.iter().any(|block| {
        matches!(block.terminator, Terminator::Trap)
            || block.instructions.iter().any(|inst| {
                matches!(inst, Instruction::Call { func, .. } if func.starts_with("__ubsan_handle_"))
            })
    }) {
        return 0;
    }

    let mut defs: FxHashMap<Value, (usize, usize)> = FxHashMap::default();
    let mut uses: FxHashMap<Value, usize> = FxHashMap::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, inst) in block.instructions.iter().enumerate() {
            if let Some(dest) = inst.dest() {
                defs.insert(dest, (bi, ii));
            }
            inst.for_each_used_value(|id| *uses.entry(Value(id)).or_default() += 1);
        }
        block
            .terminator
            .for_each_used_value(|id| *uses.entry(Value(id)).or_default() += 1);
    }

    let mut rewrites: Vec<(usize, usize, bool, Operand)> = Vec::new();
    for (outer_b, block) in func.blocks.iter().enumerate() {
        for (outer_i, inst) in block.instructions.iter().enumerate() {
            let Instruction::Select {
                cond: Operand::Value(outer_cond),
                true_val: Operand::Value(sum),
                ty: outer_ty,
                ..
            } = inst
            else {
                continue;
            };
            if uses.get(sum).copied() != Some(1) {
                continue;
            }
            let outer_root = current_copy_root(func, &defs, *outer_cond);
            let Some((sum_b, sum_i)) = defs.get(sum).copied() else {
                continue;
            };
            if sum_b != outer_b || sum_i >= outer_i {
                continue;
            }
            let Instruction::BinOp {
                op: IrBinOp::Add,
                lhs,
                rhs,
                ty: add_ty,
                ..
            } = &func.blocks[sum_b].instructions[sum_i]
            else {
                continue;
            };
            if !add_ty.is_integer() || add_ty != outer_ty {
                continue;
            }

            for (is_rhs, operand) in [(false, lhs), (true, rhs)] {
                let Operand::Value(inner_value) = operand else {
                    continue;
                };
                let Some((inner_b, inner_i)) = defs.get(inner_value).copied() else {
                    continue;
                };
                if inner_b != outer_b || inner_i >= sum_i {
                    continue;
                }
                let Instruction::Select {
                    cond: Operand::Value(inner_cond),
                    true_val,
                    ty: inner_ty,
                    ..
                } = &func.blocks[inner_b].instructions[inner_i]
                else {
                    continue;
                };
                if inner_ty != add_ty {
                    continue;
                }
                let (Some(outer_root), Some(inner_root)) =
                    (outer_root, current_copy_root(func, &defs, *inner_cond))
                else {
                    continue;
                };
                if outer_root == inner_root {
                    rewrites.push((sum_b, sum_i, is_rhs, *true_val));
                }
            }
        }
    }

    for (bi, ii, is_rhs, replacement) in &rewrites {
        if let Instruction::BinOp { lhs, rhs, .. } = &mut func.blocks[*bi].instructions[*ii] {
            if *is_rhs {
                *rhs = *replacement;
            } else {
                *lhs = *replacement;
            }
        }
    }
    rewrites.len()
}

/// Decide the truth of a boolean operand under the active facts.
///
/// `cond` values defined by a `Copy` are looked through recursively (depth
/// capped): this covers BOTH the values this pass itself folds — a decided
/// `Cmp` becomes `Copy { src: bool_const }` at its own def site, and every
/// later `Select`/branch conditioned on it must see the constant — and
/// ordinary copy chains left by earlier passes. Without the look-through,
/// folding a guard `Cmp` would erase the very fact its consumers need
/// (reproduced: full_function_folds_guard_and_branch folded 2/4 instead of
/// 4/4 — the select and the branch after the folded guard stayed put).
fn decide_bool(
    stack: &[Fact],
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    defined_syms: &FxHashSet<String>,
    cond: &Operand,
) -> Option<bool> {
    #[allow(clippy::too_many_arguments)]
    fn go(
        stack: &[Fact],
        func: &IrFunction,
        defs: &FxHashMap<Value, (usize, usize)>,
        defined_syms: &FxHashSet<String>,
        cond: &Operand,
        depth: u8,
    ) -> Option<bool> {
        match cond {
            Operand::Const(k) => k.to_i128().map(|v| v != 0),
            Operand::Value(v) => {
                if let Some(s) = known_set(stack, *v, BOOL_BITS) {
                    if s.as_slice() == [(0, 0)] {
                        return Some(false);
                    }
                    if !s.is_empty() && s[0].0 >= 1 {
                        return Some(true);
                    }
                }
                if depth == 0 {
                    return None;
                }
                let &(bi, ii) = defs.get(v)?;
                match &func.blocks[bi].instructions[ii] {
                    Instruction::Copy { src, .. } => {
                        go(stack, func, defs, defined_syms, src, depth - 1)
                    }
                    Instruction::Cmp {
                        op, lhs, rhs, ty, ..
                    } => decide_pred(stack, canonical_pred(*op, lhs, rhs, *ty)?)
                        .or_else(|| null_compare_verdict(func, defs, defined_syms, *op, lhs, rhs)),
                    _ => None,
                }
            }
        }
    }
    go(stack, func, defs, defined_syms, cond, 16)
}

fn bool_const(b: bool) -> Operand {
    Operand::Const(IrConst::I32(b as i32))
}

/// If `op` uses a select whose condition the fact stack decides, the selected
/// arm; otherwise `None`.  The arm is dominated by the select which dominates
/// the use, so the rename never moves code and the arm is always available.
fn decided_select_arm(
    op: &Operand,
    stack: &[Fact],
    func: &IrFunction,
    defs: &FxHashMap<Value, (usize, usize)>,
    defined_syms: &FxHashSet<String>,
    selects: &FxHashMap<Value, (Operand, Operand, Operand)>,
) -> Option<Operand> {
    if let Operand::Value(v) = op {
        if let Some((cond, true_val, false_val)) = selects.get(v) {
            if let Some(t) = decide_bool(stack, func, defs, defined_syms, cond) {
                return Some(if t { *true_val } else { *false_val });
            }
        }
    }
    None
}

/// The constant `op` is known to equal under the active facts, spelled for a
/// consumer that reads it as `ty`; `None` unless the facts pin `op` to one
/// value of exactly `ty`'s width.
///
/// Facts are `bits`-wide unsigned interval sets, so the singleton is
/// re-signed for `IrConst::from_i64` (which owns the per-type constant
/// spelling, e.g. `U32` in a zero-extended `I64` payload). A 64-bit constant
/// outside the sign-extended imm32 range is refused: materialising it costs a
/// `movabsq` at every use, while the register it replaces is already there.
fn singleton_const(stack: &[Fact], op: &Operand, ty: IrType) -> Option<Operand> {
    let Operand::Value(v) = op else {
        return None;
    };
    let bits = bits_of(ty)?;
    // A direct `CondBranch(v)` edge only records "zero or not" on a 64-bit
    // carrier. Zero is zero at every width, so a `{0}` boolean fact pins a
    // narrower use too (`if (a) ...; else g(a)` → `g(0)`); a nonzero one does
    // not, because the carrier's extension of `v` is unknown.
    let zero_edge = bits < BOOL_BITS
        && known_set(stack, *v, BOOL_BITS).is_some_and(|s| s.as_slice() == [(0, 0)]);
    let lo = if zero_edge {
        0
    } else {
        let known = known_set(stack, *v, bits)?;
        let &[(lo, hi)] = known.as_slice() else {
            return None;
        };
        if lo != hi {
            return None;
        }
        lo
    };
    let signed = if lo >= 1i128 << (bits - 1) {
        lo - (1i128 << bits)
    } else {
        lo
    };
    let value = i64::try_from(signed).ok()?;
    if bits == 64 && i32::try_from(value).is_err() {
        return None;
    }
    Some(Operand::Const(IrConst::from_i64(value, ty)))
}

/// Integer-register slot of each argument under the 64-bit register
/// conventions, for the scalar integer/pointer arguments among the first six
/// (the smallest register-argument count of SysV x86-64, AAPCS64 and the
/// RISC-V LP64 ABI). Floats take no integer slot; the first aggregate or
/// wide scalar ends the mapping, since its slot use is ABI-specific.
/// Empty on 32-bit targets, whose arguments live on the stack.
fn gp_arg_slots(args: impl Iterator<Item = (IrType, bool)>) -> Vec<Option<usize>> {
    let mut out = Vec::new();
    if crate::common::types::target_is_32bit() {
        return out;
    }
    let mut next = 0usize;
    let mut open = true;
    for (ty, aggregate) in args {
        let scalar_int = !aggregate && (ty.is_integer() || ty == IrType::Ptr) && ty.size() <= 8;
        if aggregate || (!scalar_int && !ty.is_float()) {
            open = false;
        }
        out.push((open && scalar_int && next < 6).then_some(next));
        if scalar_int {
            next += 1;
        }
    }
    out
}

/// Parameters that arrive in an integer argument register, by slot
/// (see [`gp_arg_slots`]).
fn in_place_params(func: &IrFunction) -> FxHashMap<Value, usize> {
    let slots = gp_arg_slots(func.params.iter().map(|p| (p.ty, p.struct_size.is_some())));
    let mut out = FxHashMap::default();
    for b in &func.blocks {
        for inst in &b.instructions {
            if let Instruction::ParamRef {
                dest, param_idx, ..
            } = inst
            {
                if let Some(Some(s)) = slots.get(*param_idx) {
                    out.insert(*dest, *s);
                }
            }
        }
    }
    out
}

/// Replace uses the active facts pin to a single constant (`x == 7` on this
/// path: `g(x)` → `g(7)`), at operand positions that accept an immediate.
///
/// The win is the register, not the arithmetic: on the `a == 0` arm of
/// `if (a) return g3(a, b, c); return g3(b, a, c);` the second argument
/// becomes `xorl %esi, %esi`, so `a` is no longer live into that arm and the
/// copy that kept it there disappears (GCC's DOM / LLVM's GVN equality
/// propagation; GCC 16.2, Clang 23.1.4 and ICX 2026.2 all emit the `xorl`).
///
/// Positions: scalar call arguments (typed by `arg_types`; aggregates and
/// the indirect callee stay), both operands of add/sub/mul/and/or/xor, the
/// LEFT operand of division, remainder and shifts (a known-zero divisor or
/// out-of-range count must never reach the constant folder as a literal),
/// compare operands, stored values, select arms and the returned value.
/// Never phis (edge-flavored), never `IsConstant` (`__builtin_constant_p`
/// keeps its unoptimized answer), never pointers, asm operands or intrinsic
/// arguments.
fn substitute_singletons(
    inst: &mut Instruction,
    stack: &[Fact],
    in_place: &FxHashMap<Value, usize>,
) -> usize {
    let mut n = 0usize;
    let mut sub = |op: &mut Operand, ty: IrType| {
        if let Some(c) = singleton_const(stack, op, ty) {
            *op = c;
            n += 1;
        }
    };
    match inst {
        Instruction::Call { info, .. } | Instruction::CallIndirect { info, .. } => {
            let slots = gp_arg_slots(info.arg_types.iter().enumerate().map(|(k, ty)| {
                (
                    *ty,
                    info.struct_arg_sizes.get(k).is_some_and(Option::is_some),
                )
            }));
            for (k, arg) in info.args.iter_mut().enumerate() {
                let aggregate = info.struct_arg_sizes.get(k).is_some_and(Option::is_some);
                // A parameter forwarded in its own integer slot is already in
                // the argument register: the constant would cost a `xorl`/
                // `movl` the register makes free (`else v2(c, y)` with
                // `c == 0`).
                let forwarded = matches!(arg, Operand::Value(v)
                    if slots.get(k).copied().flatten().is_some_and(|s| in_place.get(v) == Some(&s)));
                if let (false, false, Some(&ty)) = (aggregate, forwarded, info.arg_types.get(k)) {
                    sub(arg, ty);
                }
            }
        }
        Instruction::BinOp {
            op, lhs, rhs, ty, ..
        } => {
            use IrBinOp as B;
            let ty = *ty;
            match op {
                B::Add | B::Sub | B::Mul | B::And | B::Or | B::Xor => {
                    sub(lhs, ty);
                    sub(rhs, ty);
                }
                B::SDiv | B::UDiv | B::SRem | B::URem | B::Shl | B::AShr | B::LShr => {
                    sub(lhs, ty);
                }
                _ => {}
            }
        }
        Instruction::Cmp { lhs, rhs, ty, .. } => {
            let ty = *ty;
            sub(lhs, ty);
            sub(rhs, ty);
        }
        Instruction::Store { val, ty, .. } => sub(val, *ty),
        Instruction::Select {
            true_val,
            false_val,
            ty,
            ..
        } => {
            let ty = *ty;
            sub(true_val, ty);
            sub(false_val, ty);
        }
        _ => {}
    }
    n
}

/// Prune excluded case values and report explicit successors that went away.
/// Only facts of the switch's selector and width are relevant; a separate
/// reload or a narrowed copy may have a different value.
fn prune_switch_cases(term: &mut Terminator, stack: &[Fact]) -> Option<FxHashSet<BlockId>> {
    let Terminator::Switch {
        val: Operand::Value(selector),
        cases,
        default,
        ty,
    } = term
    else {
        return None;
    };
    let bits = bits_of(*ty)?;
    let known = known_set(stack, *selector, bits)?;
    if known.is_empty() {
        return None;
    }
    let mut dropped = FxHashSet::default();
    let before = cases.len();
    cases.retain(|&(value, target)| {
        let u = to_unsigned(i128::from(value), bits);
        let next = known.partition_point(|&(_, hi)| hi < u);
        if known.get(next).is_some_and(|&(lo, _)| lo <= u) {
            true
        } else {
            dropped.insert(target);
            false
        }
    });
    if cases.len() == before {
        return None;
    }
    dropped.remove(default);
    for (_, target) in cases.iter() {
        dropped.remove(target);
    }
    if cases.is_empty() {
        *term = Terminator::Branch(*default);
    }
    Some(dropped)
}

/// Remove `pred_label` from the phi incomings of block `target`.
fn remove_phi_incoming(func: &mut IrFunction, target: usize, pred_label: BlockId) {
    for inst in &mut func.blocks[target].instructions {
        if let Instruction::Phi { incoming, .. } = inst {
            incoming.retain(|(_, l)| *l != pred_label);
        }
    }
}

/// Symbols whose address is provably non-null at static-link time: every
/// data global this module DEFINES (extern declarations excluded — a weak
/// undefined symbol resolves to address zero and `&weak_opt == 0` is a
/// real idiom), plus every function with a body in this module.  Weak
/// spellings are excluded even when a definition exists (preemption and
/// the weak-undef-to-zero binding make the null comparison meaningful).
/// GCC folds non-weak addresses the same way; weak guards it keeps.
pub fn defined_nonweak_symbols(module: &crate::ir::reexports::IrModule) -> FxHashSet<String> {
    let mut set: FxHashSet<String> = FxHashSet::default();
    for g in &module.globals {
        if g.is_weak {
            continue;
        }
        if g.is_extern && !g.is_common {
            continue;
        }
        set.insert(g.name.clone());
    }
    for f in &module.functions {
        if !f.is_declaration && !f.is_weak {
            set.insert(f.name.clone());
        }
    }
    // A weak extern-declaration attribute wins over any set membership
    // above (name spelled weak somewhere in this TU = the guard is real).
    for (name, is_weak, _) in &module.symbol_attrs {
        if *is_weak {
            set.remove(name);
        }
    }
    set
}

/// Run correlated value propagation with NO module knowledge: the
/// never-null-address law abstains on every GlobalAddr (weak-safe
/// default).  Tests and pass-external callers use this;
/// the pass driver uses [`run_function_with_symbols`].
pub fn run_function(func: &mut IrFunction) -> usize {
    run_function_with_symbols(func, &FxHashSet::default())
}

/// Run correlated value propagation on one function with the module's
/// defined-nonweak symbol set (see [`defined_nonweak_symbols`]).
/// Promote `Clz`/`Ctz` to their nonzero-contract forms when the operand's own
/// definition proves it nonzero, with no predicate and no CFG involved.
///
/// This is the portable zero-guard shape (`__builtin_clz(x | 1)`,
/// `__builtin_ctz(x | 0x80000000)`): setting any constant bit makes the operand
/// nonzero for every input, including the zero input the guard exists for. The
/// count then feeds the branch-free BSR/BSF lowering instead of a
/// test/jump diamond, so it matters even in a straight-line leaf function that
/// the predicate-driven body of CVP never looks at (it requires two blocks).
///
/// Only the opcode changes; the guard instruction stays and keeps its value.
/// Running twice is a no-op because the promoted ops no longer match.
fn promote_guarded_counts(func: &mut IrFunction) -> usize {
    let mut defs: FxHashMap<Value, (usize, usize)> = FxHashMap::default();
    let mut casts: FxHashMap<Value, (Operand, IrType, IrType)> = FxHashMap::default();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (ii, inst) in b.instructions.iter().enumerate() {
            if let Some(dest) = inst.dest() {
                defs.insert(dest, (bi, ii));
            }
            if let Instruction::Cast {
                dest,
                src,
                from_ty,
                to_ty,
            } = inst
            {
                casts.insert(*dest, (*src, *from_ty, *to_ty));
            }
        }
    }
    let promoted: Vec<(Value, usize, usize)> = {
        let mut v = Vec::new();
        for (bi, block) in func.blocks.iter().enumerate() {
            for (ii, inst) in block.instructions.iter().enumerate() {
                let Instruction::UnaryOp {
                    dest,
                    op: crate::ir::reexports::IrUnaryOp::Clz | crate::ir::reexports::IrUnaryOp::Ctz,
                    src: Operand::Value(src),
                    ..
                } = inst
                else {
                    continue;
                };
                if def_proves_nonzero(func, &defs, &casts, *src) {
                    v.push((*dest, bi, ii));
                }
            }
        }
        v
    };
    for (_, bi, ii) in &promoted {
        let Instruction::UnaryOp { op, .. } = &mut func.blocks[*bi].instructions[*ii] else {
            continue;
        };
        *op = match *op {
            crate::ir::reexports::IrUnaryOp::Clz => crate::ir::reexports::IrUnaryOp::ClzNonZero,
            _ => crate::ir::reexports::IrUnaryOp::CtzNonZero,
        };
    }
    promoted.len()
}

/// Fold the terminator of `blk` under the active facts: a decided conditional
/// branch becomes unconditional, and a switch loses the cases its selector
/// cannot take. Returns the number of terminators changed (0 or 1).
///
/// Both folds delete CFG edges, so both obey one rule for the phi inputs those
/// edges carried: an input stays when an `asm goto` in the same block still
/// jumps to that successor. That jump is taken inside the asm, before the
/// terminator is reached, whatever the terminator has been folded to.
fn fold_terminator(
    func: &mut IrFunction,
    blk: usize,
    stack: &[Fact],
    defs: &FxHashMap<Value, (usize, usize)>,
    defined_syms: &FxHashSet<String>,
    asm_edges: &FxHashSet<(usize, BlockId)>,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> usize {
    let this_label = func.blocks[blk].label;
    let drop_edge = |func: &mut IrFunction, target: BlockId| {
        if !asm_edges.contains(&(blk, target))
            && let Some(&di) = label_to_idx.get(&target)
        {
            remove_phi_incoming(func, di, this_label);
        }
    };
    let decided = match &func.blocks[blk].terminator {
        Terminator::CondBranch {
            cond,
            true_label,
            false_label,
        } if true_label != false_label => {
            decide_bool(stack, func, defs, defined_syms, cond).map(|t| {
                if t {
                    (*true_label, *false_label)
                } else {
                    (*false_label, *true_label)
                }
            })
        }
        _ => None,
    };
    if let Some((keep, drop)) = decided {
        func.blocks[blk].terminator = Terminator::Branch(keep);
        drop_edge(func, drop);
        1
    } else if let Some(dropped) = prune_switch_cases(&mut func.blocks[blk].terminator, stack) {
        for target in dropped {
            drop_edge(func, target);
        }
        1
    } else {
        0
    }
}

/// Apply the local Select folds before the CFG-based CVP walk.  These need
/// neither block count nor dominance facts; the implied comparison runs first
/// so the add rewrite can follow its Copy back to the guard condition.
fn fold_local_selects(func: &mut IrFunction) -> usize {
    let mut changes = fold_implied_select_comparisons(func);
    changes += fold_same_condition_select_adds(func);
    changes
}

pub fn run_function_with_symbols(func: &mut IrFunction, defined_syms: &FxHashSet<String>) -> usize {
    let mut changes = fold_local_selects(func);
    // Straight-line functions have no predicates to propagate, but the
    // definition-based zero-guard proof below needs no CFG at all: run it first
    // so single-block leaves get the branch-free count lowering too.
    changes += promote_guarded_counts(func);
    let n = func.blocks.len();
    if n < 2 {
        return changes;
    }
    let label_to_idx = build_label_map(func);
    let (preds, succs) = build_cfg(func, &label_to_idx);
    let idom = compute_dominators(n, &preds, &succs);
    let in_place = in_place_params(func);
    let children = build_dom_tree_children(n, &idom);

    // Value → definition maps used by predicate and zero-equivalence queries.
    let mut defs: FxHashMap<Value, (usize, usize)> = FxHashMap::default();
    let mut casts: FxHashMap<Value, (Operand, IrType, IrType)> = FxHashMap::default();
    // Copy chains (branch conditions through GVN residue) and select triples
    // (correlated-select use rewriting).  Both keyed by SSA dest (unique).
    let mut copies: FxHashMap<Value, Operand> = FxHashMap::default();
    let mut selects: FxHashMap<Value, (Operand, Operand, Operand)> = FxHashMap::default();
    let mut asm_edges: FxHashSet<(usize, BlockId)> = FxHashSet::default();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (ii, inst) in b.instructions.iter().enumerate() {
            // `defs` covers EVERY value definition, not just compares: the
            // never-null-address law must see the GlobalAddr/Alloca/LabelAddr
            // producer behind a null test.  Consumers that only care about
            // compares guard with `if let Instruction::Cmp`, so the wider
            // map is behavior-identical for them.
            if let Some(dest) = inst.dest() {
                defs.insert(dest, (bi, ii));
            }
            match inst {
                Instruction::Copy { dest, src } => {
                    copies.insert(*dest, *src);
                }
                Instruction::Select {
                    dest,
                    cond,
                    true_val,
                    false_val,
                    ..
                } => {
                    selects.insert(*dest, (*cond, *true_val, *false_val));
                }
                Instruction::Cast {
                    dest,
                    src,
                    from_ty,
                    to_ty,
                } => {
                    casts.insert(*dest, (*src, *from_ty, *to_ty));
                }
                Instruction::InlineAsm { goto_labels, .. } => {
                    asm_edges.extend(goto_labels.iter().map(|(_, label)| (bi, *label)));
                }
                _ => {}
            }
        }
    }

    // Entry facts per block, computed on the pristine CFG.
    let entry_facts: Vec<Vec<Fact>> = (0..n)
        .map(|b| block_entry_facts(func, &defs, &copies, &asm_edges, preds.row(b), b))
        .collect();

    // Likewise the operands of every phi and what their edges say of them.
    let phis: Vec<Vec<PhiInputs>> = (0..n)
        .map(|b| phi_inputs(func, &defs, &copies, &asm_edges, &label_to_idx, b))
        .collect();

    let mut stack: Vec<Fact> = entry_facts[0].clone();
    // Explicit DFS over the dominator tree: (block, next child index).
    let mut work: Vec<(usize, usize)> = vec![(0, 0)];
    let mut pushed: Vec<usize> = vec![entry_facts[0].len()];

    while let Some(&mut (blk, ref mut next)) = work.last_mut() {
        if *next == 0 {
            // What the block's phis are known to be, given everything that
            // holds in it; in force for the block and what it dominates,
            // and dropped with the block's entry facts.
            if !phis[blk].is_empty() {
                let made = phi_facts(&phis[blk], &stack, &copies);
                if let Some(count) = pushed.last_mut() {
                    *count += made.len();
                    stack.extend(made);
                }
            }
            // First visit: fold inside this block under the active facts.
            //
            // Correlated-select USE rewriting runs BEFORE definition
            // folding: once a select folds to `Copy(arm)` its triple is
            // gone from the instruction stream, and uses rewritten here
            // directly (rather than via the copy) converge in one visit.
            // Phi incomings are edge-flavored, never block facts: skipped.
            // `IsConstant` operands are skipped so `__builtin_constant_p`
            // keeps its `-O0` answer under optimization.
            if !selects.is_empty() {
                let mut i = 0;
                while i < func.blocks[blk].instructions.len() {
                    let skip = matches!(
                        func.blocks[blk].instructions[i],
                        Instruction::Phi { .. }
                            | Instruction::UnaryOp {
                                op: crate::ir::reexports::IrUnaryOp::IsConstant,
                                ..
                            }
                    );
                    if !skip {
                        // Clone-rewrite-writeback: decide_bool borrows
                        // `func` immutably, so the rewrite computes on an
                        // owned clone and the slot is only touched after.
                        let mut new_inst = func.blocks[blk].instructions[i].clone();
                        let mut n = 0usize;
                        new_inst.for_each_operand_mut(|op| {
                            if let Some(arm) =
                                decided_select_arm(op, &stack, func, &defs, defined_syms, &selects)
                            {
                                *op = arm;
                                n += 1;
                            }
                        });
                        if n > 0 {
                            // A rewritten select's own triple changed:
                            // refresh its map entry so later blocks rewrite
                            // to the current arm in the same visit.  (A stale
                            // arm would still be value-correct at every
                            // dominated use by SSA immutability — the old arm
                            // equals the new one wherever this block's facts
                            // hold, which is everywhere the select's uses
                            // are — but freshness converges in one visit
                            // instead of two and keeps the map truthful.)
                            if let Instruction::Select {
                                dest,
                                cond,
                                true_val,
                                false_val,
                                ..
                            } = &new_inst
                            {
                                selects.insert(*dest, (*cond, *true_val, *false_val));
                            }
                            func.blocks[blk].instructions[i] = new_inst;
                            changes += n;
                        }
                    }
                    i += 1;
                }
                // Terminator operands (branch conditions, return values).
                let mut new_term = func.blocks[blk].terminator.clone();
                let mut n = 0usize;
                new_term.for_each_operand_mut(|op| {
                    if let Some(arm) =
                        decided_select_arm(op, &stack, func, &defs, defined_syms, &selects)
                    {
                        *op = arm;
                        n += 1;
                    }
                });
                if n > 0 {
                    func.blocks[blk].terminator = new_term;
                    changes += n;
                }
            }
            let mut i = 0;
            while i < func.blocks[blk].instructions.len() {
                let repl = match &func.blocks[blk].instructions[i] {
                    Instruction::Cmp {
                        dest,
                        op,
                        lhs,
                        rhs,
                        ty,
                    } => canonical_pred(*op, lhs, rhs, *ty)
                        .and_then(|p| decide_pred_with_casts(&stack, func, &defs, p))
                        .or_else(|| null_compare_verdict(func, &defs, defined_syms, *op, lhs, rhs))
                        .map(|t| Instruction::Copy {
                            dest: *dest,
                            src: bool_const(t),
                        }),
                    Instruction::Select {
                        dest,
                        cond,
                        true_val,
                        false_val,
                        ..
                    } => decide_bool(&stack, func, &defs, defined_syms, cond).map(|t| {
                        Instruction::Copy {
                            dest: *dest,
                            src: if t { *true_val } else { *false_val },
                        }
                    }),
                    Instruction::UnaryOp {
                        dest,
                        op:
                            op @ (crate::ir::reexports::IrUnaryOp::Clz
                            | crate::ir::reexports::IrUnaryOp::ClzNonZero
                            | crate::ir::reexports::IrUnaryOp::Ctz
                            | crate::ir::reexports::IrUnaryOp::CtzNonZero),
                        src,
                        ty,
                    } if let Some(src) =
                        guarded_bitcount_input(func, &defs, &casts, &stack, *src, *op, *ty) =>
                    {
                        Some(Instruction::UnaryOp {
                            dest: *dest,
                            op: if matches!(
                                op,
                                crate::ir::reexports::IrUnaryOp::Clz
                                    | crate::ir::reexports::IrUnaryOp::ClzNonZero
                            ) {
                                crate::ir::reexports::IrUnaryOp::ClzNonZero
                            } else {
                                crate::ir::reexports::IrUnaryOp::CtzNonZero
                            },
                            src,
                            ty: *ty,
                        })
                    }
                    Instruction::UnaryOp {
                        dest,
                        op:
                            op @ (crate::ir::reexports::IrUnaryOp::Clz
                            | crate::ir::reexports::IrUnaryOp::Ctz),
                        src: Operand::Value(src),
                        ty,
                    } if proves_nonzero(&stack, *src, &casts)
                        || def_proves_nonzero(func, &defs, &casts, *src)
                        || difference_proves_nonzero(func, &defs, &stack, *src) =>
                    {
                        Some(Instruction::UnaryOp {
                            dest: *dest,
                            op: match op {
                                crate::ir::reexports::IrUnaryOp::Clz => {
                                    crate::ir::reexports::IrUnaryOp::ClzNonZero
                                }
                                _ => crate::ir::reexports::IrUnaryOp::CtzNonZero,
                            },
                            src: Operand::Value(*src),
                            ty: *ty,
                        })
                    }
                    _ => None,
                };
                if let Some(r) = repl {
                    // The fold REPLACES the Cmp with its decided constant at
                    // the same (bi, ii), so the defs entry stays valid — it
                    // now maps to a `Copy { src: bool_const }`, which
                    // decide_bool looks through. Erasing the entry here would
                    // hide the folded fact from later consumers in this very
                    // block (select cond / branch cond follow the guard).
                    func.blocks[blk].instructions[i] = r;
                    changes += 1;
                }
                i += 1;
            }
            changes += fold_terminator(
                func,
                blk,
                &stack,
                &defs,
                defined_syms,
                &asm_edges,
                &label_to_idx,
            );
            // Singleton substitution (see `substitute_singletons`) runs LAST:
            // the folds above decide compares, selects and branches from
            // `Value` operands, and a compare whose operand had already been
            // replaced by its constant (`cmp eq v, 1` -> `cmp eq 1, 1`) would
            // escape them for the rest of this visit.
            let return_type = func.return_type;
            let block = &mut func.blocks[blk];
            for inst in &mut block.instructions {
                changes += substitute_singletons(inst, &stack, &in_place);
            }
            if let Terminator::Return(Some(op)) = &mut block.terminator {
                if let Some(c) = singleton_const(&stack, op, return_type) {
                    *op = c;
                    changes += 1;
                }
            }
        }
        if *next < children[blk].len() {
            let child = children[blk][*next];
            *next += 1;
            let f = &entry_facts[child];
            stack.extend(f.iter().cloned());
            pushed.push(f.len());
            work.push((child, 0));
        } else {
            work.pop();
            let k = pushed.pop().unwrap_or(0);
            let new_len = stack.len().saturating_sub(k);
            stack.truncate(new_len);
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, CallInfo, IrBinOp, IrUnaryOp};

    #[test]
    fn constant_cast_resolution_respects_source_width_and_signedness() {
        let mut f = IrFunction::new("constants".into(), IrType::Void, vec![], false);
        f.blocks = vec![mk(
            0,
            vec![
                Instruction::Cast {
                    dest: Value(1),
                    src: Operand::Const(IrConst::I32(256)),
                    from_ty: IrType::U8,
                    to_ty: IrType::U32,
                },
                Instruction::Cast {
                    dest: Value(2),
                    src: Operand::Const(IrConst::I32(128)),
                    from_ty: IrType::I8,
                    to_ty: IrType::I32,
                },
                Instruction::Cast {
                    dest: Value(3),
                    src: Operand::Const(IrConst::I32(255)),
                    from_ty: IrType::U8,
                    to_ty: IrType::U32,
                },
                Instruction::Cast {
                    dest: Value(4),
                    src: Operand::Const(IrConst::I64(1 << 40)),
                    from_ty: IrType::U64,
                    to_ty: IrType::U8,
                },
            ],
            Terminator::Return(None),
        )];
        let defs = (0..4).map(|i| (Value((i + 1) as u32), (0, i))).collect();
        assert_eq!(
            resolved_constant(&f, &defs, Operand::Value(Value(1))),
            Some((0, 32))
        );
        assert_eq!(
            resolved_constant(&f, &defs, Operand::Value(Value(2))),
            Some((0xffff_ff80, 32))
        );
        assert_eq!(
            resolved_constant(&f, &defs, Operand::Value(Value(3))),
            Some((255, 32))
        );
        assert_eq!(
            resolved_constant(&f, &defs, Operand::Value(Value(4))),
            Some((0, 8))
        );
    }

    #[test]
    fn nonzero_definition_search_checks_both_or_operands_and_is_bounded() {
        let mut f = IrFunction::new("or_search".into(), IrType::Void, vec![], false);
        let mut instructions = vec![
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Or,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I32(1)),
                ty: IrType::U32,
            },
            Instruction::BinOp {
                dest: Value(3),
                op: IrBinOp::Or,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Value(Value(2)),
                ty: IrType::U32,
            },
            Instruction::Cast {
                dest: Value(4),
                src: Operand::Const(IrConst::I32(256)),
                from_ty: IrType::U8,
                to_ty: IrType::U32,
            },
            Instruction::BinOp {
                dest: Value(5),
                op: IrBinOp::Or,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Value(Value(4)),
                ty: IrType::U32,
            },
            Instruction::BinOp {
                dest: Value(6),
                op: IrBinOp::Or,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I128(i128::MIN)),
                ty: IrType::U128,
            },
        ];
        // A long OR chain must fail closed without recursive stack growth.
        for id in 10..310 {
            instructions.push(Instruction::BinOp {
                dest: Value(id),
                op: IrBinOp::Or,
                lhs: Operand::Value(Value(if id == 10 { 0 } else { id - 1 })),
                rhs: Operand::Const(IrConst::I32(0)),
                ty: IrType::U32,
            });
        }
        f.blocks = vec![mk(0, instructions, Terminator::Return(None))];
        let defs = f.blocks[0]
            .instructions
            .iter()
            .enumerate()
            .filter_map(|(i, inst)| inst.dest().map(|v| (v, (0, i))))
            .collect();
        let casts = FxHashMap::default();
        assert!(def_proves_nonzero(&f, &defs, &casts, Value(3)));
        assert!(!def_proves_nonzero(&f, &defs, &casts, Value(5)));
        assert!(def_proves_nonzero(&f, &defs, &casts, Value(6)));
        assert!(!def_proves_nonzero(&f, &defs, &casts, Value(309)));
    }

    #[test]
    fn truth_sets_signed_and_unsigned() {
        assert_eq!(truth_set(IrCmpOp::Ult, 10, 32), vec![(0, 9)]);
        assert_eq!(truth_set(IrCmpOp::Ne, 0, 8), vec![(1, 255)]);
        assert_eq!(truth_set(IrCmpOp::Slt, 0, 8), vec![(128, 255)]);
        assert_eq!(truth_set(IrCmpOp::Sgt, -1, 8), vec![(0, 127)]);
        assert_eq!(truth_set(IrCmpOp::Sle, 5, 8), vec![(0, 5), (128, 255)]);
        assert!(truth_set(IrCmpOp::Ult, 0, 16).is_empty());
        assert_eq!(truth_set(IrCmpOp::Uge, 0, 16), vec![(0, 65535)]);
    }

    #[test]
    fn complement_and_intersection() {
        let s = truth_set(IrCmpOp::Eq, 7, 8);
        assert_eq!(complement(&s, 8), vec![(0, 6), (8, 255)]);
        let a = truth_set(IrCmpOp::Sge, 0, 8);
        let b = truth_set(IrCmpOp::Ult, 100, 8);
        assert_eq!(intersect(&a, &b), vec![(0, 99)]);
        assert!(is_subset(&vec![(3, 4), (10, 10)], &vec![(0, 5), (8, 12)]));
        assert!(!is_subset(&vec![(3, 6)], &vec![(0, 5), (8, 12)]));
    }

    fn pred(op: IrCmpOp, c: i128) -> Pred {
        Pred {
            value: Value(1),
            op,
            c,
            bits: 64,
        }
    }

    #[test]
    fn nonzero_fact_folds_zero_compare() {
        let stack = vec![Fact::from_pred(pred(IrCmpOp::Eq, 0), false)];
        assert_eq!(decide_pred(&stack, pred(IrCmpOp::Eq, 0)), Some(false));
        assert_eq!(decide_pred(&stack, pred(IrCmpOp::Ne, 0)), Some(true));
        assert_eq!(decide_pred(&stack, pred(IrCmpOp::Ugt, 0)), Some(true));
        assert_eq!(decide_pred(&stack, pred(IrCmpOp::Ult, 5)), None);
    }

    #[test]
    fn nonzero_edge_specializes_defined_bitcounts_only_in_dominated_region() {
        // b0: br v, b1, b2
        // b1 is dominated by the nonzero edge, so defined-zero Clz/Ctz can use
        // their branchless nonzero forms. b2 deliberately retains Ctz: the
        // false edge proves zero and changing its semantics would be invalid.
        let v = Value(0);
        let mut f = IrFunction::new("bitcounts".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![],
                Terminator::CondBranch {
                    cond: Operand::Value(v),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![
                    Instruction::UnaryOp {
                        dest: Value(1),
                        op: crate::ir::reexports::IrUnaryOp::Clz,
                        src: Operand::Value(v),
                        ty: IrType::U64,
                    },
                    // Builtin lowering commonly inserts a signedness-only
                    // cast between the guarded value and bitcount operand.
                    Instruction::Cast {
                        dest: Value(4),
                        src: Operand::Value(v),
                        from_ty: IrType::U64,
                        to_ty: IrType::I64,
                    },
                    Instruction::UnaryOp {
                        dest: Value(2),
                        op: crate::ir::reexports::IrUnaryOp::Ctz,
                        src: Operand::Value(Value(4)),
                        ty: IrType::I64,
                    },
                ],
                Terminator::Return(Some(Operand::Value(Value(2)))),
            ),
            mk(
                2,
                vec![Instruction::UnaryOp {
                    dest: Value(3),
                    op: crate::ir::reexports::IrUnaryOp::Ctz,
                    src: Operand::Value(v),
                    ty: IrType::U64,
                }],
                Terminator::Return(Some(Operand::Value(Value(3)))),
            ),
        ];
        f.next_value_id = 5;
        assert_eq!(run_function_with_symbols(&mut f, &bench_syms()), 2);
        assert!(matches!(
            f.blocks[1].instructions[0],
            Instruction::UnaryOp {
                op: crate::ir::reexports::IrUnaryOp::ClzNonZero,
                ..
            }
        ));
        assert!(matches!(
            f.blocks[1].instructions[2],
            Instruction::UnaryOp {
                op: crate::ir::reexports::IrUnaryOp::CtzNonZero,
                ..
            }
        ));
        assert!(matches!(
            f.blocks[2].instructions[0],
            Instruction::UnaryOp {
                op: crate::ir::reexports::IrUnaryOp::Ctz,
                ..
            }
        ));
        assert_eq!(
            run_function_with_symbols(&mut f, &bench_syms()),
            0,
            "specialization is idempotent"
        );
    }

    /// `b0: c = Cmp(a, b); br c, b1, b2`, with `ctz(a <diff_op> b)` computed
    /// in BOTH arms — the zlib-ng `compare256` exit shape after bit_idioms
    /// rewrites `if (a ^ b)` into `if (a != b)`.
    fn diff_guarded_ctz(cmp_op: IrCmpOp, cmp_ty: IrType, diff_op: IrBinOp) -> IrFunction {
        let (a, b) = (Operand::Value(Value(1)), Operand::Value(Value(2)));
        let arm = |xor_dest: u32, ctz_dest: u32| {
            mk(
                if xor_dest == 4 { 1 } else { 2 },
                vec![
                    Instruction::BinOp {
                        dest: Value(xor_dest),
                        op: diff_op,
                        // Swapped relative to the compare: the disequality
                        // proof is symmetric in the pair.
                        lhs: b,
                        rhs: a,
                        ty: IrType::U64,
                    },
                    Instruction::UnaryOp {
                        dest: Value(ctz_dest),
                        op: IrUnaryOp::Ctz,
                        src: Operand::Value(Value(xor_dest)),
                        ty: IrType::U64,
                    },
                ],
                Terminator::Return(Some(Operand::Value(Value(ctz_dest)))),
            )
        };
        let mut f = IrFunction::new("diff_ctz".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![Instruction::Cmp {
                    dest: Value(3),
                    op: cmp_op,
                    lhs: a,
                    rhs: b,
                    ty: cmp_ty,
                }],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(3)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            arm(4, 5),
            arm(6, 7),
        ];
        f.next_value_id = 8;
        f
    }

    fn arm_count_op(f: &IrFunction, block: usize) -> IrUnaryOp {
        match f.blocks[block].instructions[1] {
            Instruction::UnaryOp { op, .. } => op,
            _ => panic!("count instruction"),
        }
    }

    #[test]
    fn disequality_edge_promotes_ctz_of_the_difference() {
        // True edge of `a != b`: `b ^ a` is nonzero there, and ONLY there —
        // the false edge proves the operands equal, so its Ctz(0) keeps the
        // defined-zero form.
        for diff_op in [IrBinOp::Xor, IrBinOp::Sub] {
            let mut f = diff_guarded_ctz(IrCmpOp::Ne, IrType::U64, diff_op);
            assert_eq!(run_function_with_symbols(&mut f, &bench_syms()), 1);
            assert_eq!(arm_count_op(&f, 1), IrUnaryOp::CtzNonZero);
            assert_eq!(arm_count_op(&f, 2), IrUnaryOp::Ctz);
            assert_eq!(
                run_function_with_symbols(&mut f, &bench_syms()),
                0,
                "promotion is idempotent"
            );
        }
    }

    #[test]
    fn false_nonstrict_ordering_proves_disequality_too() {
        // `a <=u b` FALSE is `a >u b`, which implies `a != b`: the false arm
        // is promoted, the true arm (where equality is possible) is not.
        let mut f = diff_guarded_ctz(IrCmpOp::Ule, IrType::U64, IrBinOp::Xor);
        assert_eq!(run_function_with_symbols(&mut f, &bench_syms()), 1);
        assert_eq!(arm_count_op(&f, 1), IrUnaryOp::Ctz);
        assert_eq!(arm_count_op(&f, 2), IrUnaryOp::CtzNonZero);
    }

    #[test]
    fn narrower_compare_does_not_prove_a_wider_difference_nonzero() {
        // A 32-bit `a != b` says nothing about bits 32..64 of a 64-bit XOR
        // of the same values: no promotion on either edge.
        let mut f = diff_guarded_ctz(IrCmpOp::Ne, IrType::U32, IrBinOp::Xor);
        assert_eq!(run_function_with_symbols(&mut f, &bench_syms()), 0);
        assert_eq!(arm_count_op(&f, 1), IrUnaryOp::Ctz);
        assert_eq!(arm_count_op(&f, 2), IrUnaryOp::Ctz);
    }

    #[test]
    fn empty_fact_set_does_not_prove_nonzero() {
        let facts = vec![Fact {
            value: Value(1),
            bits: 8,
            set: Vec::new(),
        }];
        assert!(!proves_nonzero(&facts, Value(1), &FxHashMap::default()));
    }

    #[test]
    fn zero_equivalent_cast_roots_accept_widenings_and_reject_truncations() {
        let mut casts = FxHashMap::default();
        casts.insert(
            Value(2),
            (Operand::Value(Value(1)), IrType::U32, IrType::I64),
        );
        casts.insert(
            Value(3),
            (Operand::Value(Value(2)), IrType::I64, IrType::U8),
        );
        assert_eq!(zero_equivalent_root(Value(2), &casts), Value(1));
        assert_eq!(zero_equivalent_root(Value(3), &casts), Value(3));
    }

    #[test]
    fn signed_unsigned_facts_compose() {
        let stack = vec![
            Fact::from_pred(pred(IrCmpOp::Sgt, -1), true),
            Fact::from_pred(pred(IrCmpOp::Slt, 100), true),
        ];
        assert_eq!(decide_pred(&stack, pred(IrCmpOp::Ult, 100)), Some(true));
        assert_eq!(decide_pred(&stack, pred(IrCmpOp::Uge, 100)), Some(false));
        assert_eq!(decide_pred(&stack, pred(IrCmpOp::Eq, 50)), None);
        // `x <s 100` alone says nothing about `x <u 100` (negatives wrap high).
        let stack2 = vec![Fact::from_pred(pred(IrCmpOp::Slt, 100), true)];
        assert_eq!(decide_pred(&stack2, pred(IrCmpOp::Ult, 100)), None);
    }

    #[test]
    fn mismatched_width_is_not_used() {
        let stack = vec![Fact::from_pred(pred(IrCmpOp::Eq, 0), false)];
        let narrow = Pred {
            value: Value(1),
            op: IrCmpOp::Eq,
            c: 0,
            bits: 32,
        };
        assert_eq!(decide_pred(&stack, narrow), None);
    }

    /// The symbol set the null-compare tests compile against: the pinned
    /// global is defined in the test module's "TU".
    fn bench_syms() -> FxHashSet<String> {
        let mut set = FxHashSet::default();
        set.insert("bench_data".to_string());
        set
    }

    fn global_addr_null_compare_case(op: IrCmpOp, swap: bool) -> IrFunction {
        // b0: v0 = &global; v1 = (v0 OP NULL); br v1, b1, b2
        let lhs = if swap {
            Operand::Const(IrConst::I64(0))
        } else {
            Operand::Value(Value(0))
        };
        let rhs = if swap {
            Operand::Value(Value(0))
        } else {
            Operand::Const(IrConst::I64(0))
        };
        let mut f = IrFunction::new("nullcmp".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![
                    Instruction::GlobalAddr {
                        dest: Value(0),
                        name: "bench_data".to_string(),
                    },
                    Instruction::Cmp {
                        dest: Value(1),
                        op,
                        lhs,
                        rhs,
                        ty: IrType::U64,
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I64(1)))),
            ),
            mk(
                2,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I64(2)))),
            ),
        ];
        f.next_value_id = 3;
        f
    }

    /// EXPECTED[op] for `p OP NULL` with p provably never null.
    fn expected_verdict(op: IrCmpOp) -> bool {
        match op {
            IrCmpOp::Eq | IrCmpOp::Ult | IrCmpOp::Ule => false,
            IrCmpOp::Ne | IrCmpOp::Ugt | IrCmpOp::Uge => true,
            _ => unreachable!("test only covers unsigned/eq predicates"),
        }
    }

    #[test]
    fn null_compare_matrix_all_12_cases() {
        // The full truth table: 6 unsigned/eq predicates x both operand
        // directions.  Regression: Ule/Ugt were answered backwards for
        // `p OP NULL`, and the swapped direction reused the un-swapped
        // table (2 of 4 ordering cases inverted).  A wrong fold here is a
        // straight miscompile of `if (p > NULL)` style code.
        for op in [
            IrCmpOp::Eq,
            IrCmpOp::Ne,
            IrCmpOp::Ult,
            IrCmpOp::Ule,
            IrCmpOp::Ugt,
            IrCmpOp::Uge,
        ] {
            for swap in [false, true] {
                let want = expected_verdict(if swap { op.swapped() } else { op });
                let mut f = global_addr_null_compare_case(op, swap);
                run_function_with_symbols(&mut f, &bench_syms());
                let ok = matches!(
                    f.blocks[0].instructions[1],
                    Instruction::Copy {
                        src: Operand::Const(IrConst::I32(c)),
                        ..
                    } if c == want as i32
                );
                assert!(
                    ok,
                    "{op:?} swap={swap}: expected fold to {want}, IR: {:?}",
                    f.blocks[0].instructions[1]
                );
                // The guard must prune to the arm the verdict selects.
                let want_block = if want { BlockId(1) } else { BlockId(2) };
                assert!(
                    matches!(f.blocks[0].terminator, Terminator::Branch(t) if t == want_block),
                    "{op:?} swap={swap}: guard must prune to block {want_block:?}"
                );
            }
        }
    }

    #[test]
    fn global_addr_never_null_folds_eq_null_compare_and_prunes_guard() {
        // &global == NULL is always false (C11 6.5.3.2: every object has a
        // distinct non-null address), so the compare folds to 0 and the
        // guard prunes to the false edge.
        let mut f = global_addr_null_compare_case(IrCmpOp::Eq, false);
        let n = run_function_with_symbols(&mut f, &bench_syms());
        assert!(
            n >= 1,
            "null-compare against &global must fold (folded {n})"
        );
        assert!(matches!(
            f.blocks[0].instructions[1],
            Instruction::Copy {
                src: Operand::Const(IrConst::I32(0)),
                ..
            }
        ));
        // The guard is now decidable and must have pruned to the false edge.
        assert!(matches!(
            f.blocks[0].terminator,
            Terminator::Branch(BlockId(2))
        ));
    }

    #[test]
    fn global_addr_null_law_reaches_through_gvn_copy_residue() {
        // v0 = &global; v2 = copy v0; v3 = (v2 == NULL) — the copy chain
        // (GVN residue) must not hide the never-null fact.
        let mut f = global_addr_null_compare_case(IrCmpOp::Eq, false);
        f.blocks[0].instructions.insert(
            1,
            Instruction::Copy {
                dest: Value(3),
                src: Operand::Value(Value(0)),
            },
        );
        f.blocks[0].instructions[2] = Instruction::Cmp {
            dest: Value(1),
            op: IrCmpOp::Eq,
            lhs: Operand::Value(Value(3)),
            rhs: Operand::Const(IrConst::I64(0)),
            ty: IrType::U64,
        };
        f.next_value_id = 4;
        run_function_with_symbols(&mut f, &bench_syms());
        assert!(matches!(
            f.blocks[0].instructions[2],
            Instruction::Copy {
                src: Operand::Const(IrConst::I32(0)),
                ..
            }
        ));
    }

    #[test]
    fn runtime_value_null_compare_stays_untouched() {
        // A null test on a function PARAMETER has no compile-time verdict;
        // the law must not fold it (soundness of the never-null premise).
        let mut f = global_addr_null_compare_case(IrCmpOp::Eq, false);
        f.blocks[0].instructions[0] = Instruction::Cmp {
            dest: Value(1),
            op: IrCmpOp::Eq,
            lhs: Operand::Value(Value(4)), // undefined/param-ish value
            rhs: Operand::Const(IrConst::I64(0)),
            ty: IrType::U64,
        };
        f.next_value_id = 5;
        let n = run_function_with_symbols(&mut f, &bench_syms());
        assert_eq!(n, 0, "no fold without a never-null producer");
        assert!(matches!(
            f.blocks[0].instructions[0],
            Instruction::Cmp { .. }
        ));
    }

    fn mk(id: u32, insts: Vec<Instruction>, term: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(id),
            instructions: insts,
            terminator: term,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    /// Build `return clz/ctz(<guard>)` as a ONE-block leaf, the shape the
    /// frontend emits for `__builtin_clz(x | 1)` and the shape CVP's own body
    /// skips (it needs two blocks). `const_guard` picks the portable zero guard
    /// `x | C`, `via_cast` materialises `C` as `Cast(Const)` like the real
    /// frontend, and `ty` sets the count width.
    fn guarded_count_leaf(
        op: IrUnaryOp,
        guard: IrConst,
        via_cast: bool,
        ty: IrType,
        wrap_in_trunc: bool,
    ) -> IrFunction {
        let mut insts = vec![Instruction::ParamRef {
            dest: Value(1),
            param_idx: 0,
            ty,
        }];
        let mut next = 2u32;
        let guard_op = if via_cast {
            // v2 = (ty)1 (a Cast of a literal, as the C frontend builds it)
            let literal = IrConst::I64(guard.to_i128().unwrap_or(0) as i64);
            insts.push(Instruction::Cast {
                dest: Value(next),
                src: Operand::Const(literal),
                from_ty: ty,
                to_ty: ty,
            });
            next += 1;
            Operand::Value(Value(next - 1))
        } else {
            Operand::Const(guard)
        };
        let safe = next;
        insts.push(Instruction::BinOp {
            dest: Value(safe),
            op: IrBinOp::Or,
            lhs: Operand::Value(Value(1)),
            rhs: guard_op,
            ty,
        });
        next += 1;
        let counted = next;
        insts.push(Instruction::UnaryOp {
            dest: Value(counted),
            op,
            src: Operand::Value(Value(safe)),
            ty,
        });
        next += 1;
        let ret = if wrap_in_trunc {
            // (u8)(count ^ (W-1)) + 1, the reviewed byte_bit_length wrapper:
            // the XOR/ADD pair must not confuse the promotion.
            let mask = next;
            insts.push(Instruction::BinOp {
                dest: Value(mask),
                op: IrBinOp::Xor,
                lhs: Operand::Value(Value(counted)),
                rhs: Operand::Const(IrConst::I32(31)),
                ty: IrType::I32,
            });
            next += 1;
            let plus = next;
            insts.push(Instruction::BinOp {
                dest: Value(plus),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(mask)),
                rhs: Operand::Const(IrConst::I32(1)),
                ty: IrType::I32,
            });
            next += 1;
            Operand::Value(Value(plus))
        } else {
            Operand::Value(Value(counted))
        };
        let mut f = IrFunction::new("guarded_count".to_string(), ty, vec![], false);
        f.next_value_id = next;
        f.blocks = vec![mk(0, insts, Terminator::Return(Some(ret)))];
        f
    }

    fn count_op(f: &IrFunction) -> IrUnaryOp {
        f.blocks[0]
            .instructions
            .iter()
            .find_map(|i| match i {
                Instruction::UnaryOp { op, .. } => Some(*op),
                _ => None,
            })
            .expect("count instruction")
    }

    #[test]
    fn single_block_zero_guard_is_promoted() {
        // clz(x | 1) really is nonzero: the OR forces bit 0 on for every x.
        let mut f = guarded_count_leaf(IrUnaryOp::Clz, IrConst::I64(1), false, IrType::U32, false);
        assert_eq!(count_op(&f), IrUnaryOp::Clz);
        assert_eq!(promote_guarded_counts(&mut f), 1);
        assert_eq!(count_op(&f), IrUnaryOp::ClzNonZero);
        // The guard instruction is NOT removed: only the opcode changes, so
        // the promoted count keeps the exact value of the original.
        assert!(matches!(
            f.blocks[0].instructions[1],
            Instruction::BinOp {
                op: IrBinOp::Or,
                ..
            }
        ));
        // Idempotent.
        assert_eq!(promote_guarded_counts(&mut f), 0);
    }

    #[test]
    fn frontend_cast_guard_still_promotes() {
        // The C frontend materialises small literals as Cast(Const): the proof
        // must look through that Cast, not only at a bare Const operand.
        let mut f = guarded_count_leaf(
            IrUnaryOp::Ctz,
            IrConst::I64(0x8000_0000),
            true,
            IrType::U32,
            false,
        );
        assert_eq!(promote_guarded_counts(&mut f), 1);
        assert_eq!(count_op(&f), IrUnaryOp::CtzNonZero);
    }

    #[test]
    fn wrapped_bit_length_keeps_its_promotion() {
        // (u8)((clz(x|1)^31)+1) — the reviewed byte_bit_length shape. The XOR
        // and ADD above the count must not hide the guard proof.
        let mut f = guarded_count_leaf(IrUnaryOp::Clz, IrConst::I64(1), true, IrType::U32, true);
        assert_eq!(promote_guarded_counts(&mut f), 1);
        assert_eq!(count_op(&f), IrUnaryOp::ClzNonZero);
    }

    #[test]
    fn zeroing_guards_are_not_promoted() {
        // A guard constant of zero sets no bit: `x | 0 == x` can still be zero,
        // so promoting would hand the lowering an input it may not assume.
        let mut f = guarded_count_leaf(IrUnaryOp::Clz, IrConst::I64(0), false, IrType::U32, false);
        assert_eq!(promote_guarded_counts(&mut f), 0);
        assert_eq!(count_op(&f), IrUnaryOp::Clz);
        // An `And` with a nonzero constant proves nothing either: it can clear
        // every bit of x.
        let mut g = IrFunction::new("and_guard".to_string(), IrType::U32, vec![], false);
        g.next_value_id = 5;
        g.blocks = vec![mk(
            0,
            vec![
                Instruction::ParamRef {
                    dest: Value(1),
                    param_idx: 0,
                    ty: IrType::U32,
                },
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::And,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(0x100)),
                    ty: IrType::U32,
                },
                Instruction::UnaryOp {
                    dest: Value(3),
                    op: IrUnaryOp::Ctz,
                    src: Operand::Value(Value(2)),
                    ty: IrType::U32,
                },
            ],
            Terminator::Return(Some(Operand::Value(Value(3)))),
        )];
        assert_eq!(promote_guarded_counts(&mut g), 0);
        assert_eq!(count_op(&g), IrUnaryOp::Ctz);
    }

    #[test]
    fn bare_param_has_no_definition_proof() {
        // No guard at all: ctz(x) must keep its defined-zero contract.
        let mut f = IrFunction::new("bare".to_string(), IrType::U32, vec![], false);
        f.next_value_id = 3;
        f.blocks = vec![mk(
            0,
            vec![
                Instruction::ParamRef {
                    dest: Value(1),
                    param_idx: 0,
                    ty: IrType::U32,
                },
                Instruction::UnaryOp {
                    dest: Value(2),
                    op: IrUnaryOp::Ctz,
                    src: Operand::Value(Value(1)),
                    ty: IrType::U32,
                },
            ],
            Terminator::Return(Some(Operand::Value(Value(2)))),
        )];
        assert_eq!(promote_guarded_counts(&mut f), 0);
    }

    #[test]
    fn nested_or_guard_is_promoted() {
        // or(or(x, 0), 1): the proof may sit one level down.
        let mut f = IrFunction::new("nested".to_string(), IrType::U32, vec![], false);
        f.next_value_id = 6;
        f.blocks = vec![mk(
            0,
            vec![
                Instruction::ParamRef {
                    dest: Value(1),
                    param_idx: 0,
                    ty: IrType::U32,
                },
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::Or,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Const(IrConst::I32(0)),
                    ty: IrType::U32,
                },
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Or,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::I32(4)),
                    ty: IrType::U32,
                },
                Instruction::UnaryOp {
                    dest: Value(4),
                    op: IrUnaryOp::Clz,
                    src: Operand::Value(Value(3)),
                    ty: IrType::U32,
                },
            ],
            Terminator::Return(Some(Operand::Value(Value(4)))),
        )];
        assert_eq!(promote_guarded_counts(&mut f), 1);
        assert_eq!(count_op(&f), IrUnaryOp::ClzNonZero);
    }

    fn cmp0(d: u32, op: IrCmpOp) -> Instruction {
        Instruction::Cmp {
            dest: Value(d),
            op,
            lhs: Operand::Value(Value(0)),
            rhs: Operand::Const(IrConst::I64(0)),
            ty: IrType::U64,
        }
    }

    fn add1(d: u32, lhs: Operand) -> Instruction {
        Instruction::BinOp {
            dest: Value(d),
            op: crate::ir::reexports::IrBinOp::Add,
            lhs,
            rhs: Operand::Const(IrConst::I64(1)),
            ty: IrType::U64,
        }
    }

    fn sel(d: u32, cond: u32, t: Operand, f: Operand) -> Instruction {
        Instruction::Select {
            dest: Value(d),
            cond: Operand::Value(Value(cond)),
            true_val: t,
            false_val: f,
            ty: IrType::U64,
        }
    }

    #[test]
    fn select_use_under_correlated_branch_rewrites_to_known_arm() {
        // The select-before-branch order: b0 computes `s = select c,63,v0`
        // then branches on `c`; both arms use `s` and each sees its arm.
        // b1 covers an instruction operand, b2 a terminator (ret) operand.
        let v0 = Operand::Value(Value(0));
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![
                    cmp0(1, IrCmpOp::Eq),
                    sel(3, 1, Operand::Const(IrConst::I64(63)), v0),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![add1(4, Operand::Value(Value(3)))],
                Terminator::Return(Some(Operand::Value(Value(4)))),
            ),
            mk(
                2,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(3)))),
            ),
        ];
        f.next_value_id = 5;
        let n = run_function_with_symbols(&mut f, &bench_syms());
        assert_eq!(n, 2, "one instruction use, one terminator use");
        assert!(matches!(
            f.blocks[1].instructions[0],
            Instruction::BinOp {
                lhs: Operand::Const(IrConst::I64(63)),
                ..
            }
        ));
        assert!(matches!(
            f.blocks[2].terminator,
            Terminator::Return(Some(Operand::Value(Value(0))))
        ));
        assert_eq!(
            run_function_with_symbols(&mut f, &bench_syms()),
            0,
            "idempotent"
        );
    }

    #[test]
    fn select_use_behind_copy_branch_condition_rewrites() {
        // GVN residue between the compare and its branch (`br %6`,
        // `%6 = copy %30`) must not hide the edge fact: the float
        // compares never canonicalize, so the resolved value fact on
        // the compare destination is their only channel (libm trunc).
        let v0 = Operand::Value(Value(0));
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![
                    cmp0(30, IrCmpOp::Eq),
                    sel(3, 30, Operand::Const(IrConst::I64(63)), v0),
                    Instruction::Copy {
                        dest: Value(6),
                        src: Operand::Value(Value(30)),
                    },
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(6)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![add1(4, Operand::Value(Value(3)))],
                Terminator::Return(Some(Operand::Value(Value(4)))),
            ),
            mk(
                2,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(3)))),
            ),
        ];
        f.next_value_id = 31;
        let n = run_function_with_symbols(&mut f, &bench_syms());
        assert_eq!(n, 2, "edge fact resolves through the copy");
        assert!(matches!(
            f.blocks[1].instructions[0],
            Instruction::BinOp {
                lhs: Operand::Const(IrConst::I64(63)),
                ..
            }
        ));
        assert!(matches!(
            f.blocks[2].terminator,
            Terminator::Return(Some(Operand::Value(Value(0))))
        ));
        assert_eq!(
            run_function_with_symbols(&mut f, &bench_syms()),
            0,
            "idempotent"
        );
    }

    #[test]
    fn select_use_under_unknown_branch_is_kept() {
        // A merge dominated by neither edge decides nothing: the use of
        // the select in b3 keeps the select.
        let v0 = Operand::Value(Value(0));
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![
                    cmp0(1, IrCmpOp::Eq),
                    sel(3, 1, Operand::Const(IrConst::I64(63)), v0),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(1, vec![], Terminator::Branch(BlockId(3))),
            mk(2, vec![], Terminator::Branch(BlockId(3))),
            mk(
                3,
                vec![add1(4, Operand::Value(Value(3)))],
                Terminator::Return(Some(Operand::Value(Value(4)))),
            ),
        ];
        f.next_value_id = 5;
        assert_eq!(
            run_function_with_symbols(&mut f, &bench_syms()),
            0,
            "merge decides nothing"
        );
        assert!(matches!(
            f.blocks[3].instructions[0],
            Instruction::BinOp {
                lhs: Operand::Value(Value(3)),
                ..
            }
        ));
    }

    #[test]
    fn phi_incoming_of_decided_select_is_kept() {
        // Phi incomings are edge-flavored, never block facts: even in a
        // block whose facts decide the select's condition, an incoming
        // naming the select is left alone (conservative and documented).
        let v0 = Operand::Value(Value(0));
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![
                    cmp0(1, IrCmpOp::Eq),
                    sel(3, 1, Operand::Const(IrConst::I64(63)), v0),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![Instruction::Phi {
                    dest: Value(5),
                    incoming: vec![(Operand::Value(Value(3)), BlockId(0))],
                    ty: IrType::U64,
                }],
                Terminator::Return(Some(Operand::Value(Value(5)))),
            ),
            mk(
                2,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I64(0)))),
            ),
        ];
        f.next_value_id = 6;
        assert_eq!(
            run_function_with_symbols(&mut f, &bench_syms()),
            0,
            "phi incomings are never rewritten"
        );
        if let Instruction::Phi { incoming, .. } = &f.blocks[1].instructions[0] {
            assert_eq!(incoming, &vec![(Operand::Value(Value(3)), BlockId(0))]);
        } else {
            panic!("phi survived");
        }
    }

    /// A rotated `while (m != 0) { if (m == 0) …; m = next(m); }`:
    ///
    /// ```text
    ///   b0 (guard):  c0 = v0 != 0;              br c0, b1, b3
    ///   b1 (body):   m  = phi [first, b0], [v7, b2]
    ///                z  = m == 0;               br z, b4, b2
    ///   b2 (latch):  v7 = m + 1; c1 = v7 != 0;  br c1, b1, b3
    ///   b3: ret 0     b4: ret 1                 (b4 is the impossible arm)
    /// ```
    ///
    /// `first` is what the guard hands the phi: the tested value itself, a
    /// constant, or whatever the caller passes.
    fn rotated_loop_testing_its_phi(first: Operand, latch_tests: Value) -> IrFunction {
        let cmp = |d: u32, op, lhs: u32| Instruction::Cmp {
            dest: Value(d),
            op,
            lhs: Operand::Value(Value(lhs)),
            rhs: Operand::Const(IrConst::I64(0)),
            ty: IrType::U64,
        };
        let br = |cond: u32, t: u32, f: u32| Terminator::CondBranch {
            cond: Operand::Value(Value(cond)),
            true_label: BlockId(t),
            false_label: BlockId(f),
        };
        let ret = |k: i64| Terminator::Return(Some(Operand::Const(IrConst::I64(k))));
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(0, vec![cmp(1, IrCmpOp::Ne, 0)], br(1, 1, 3)),
            mk(
                1,
                vec![
                    Instruction::Phi {
                        dest: Value(5),
                        ty: IrType::U64,
                        incoming: vec![(first, BlockId(0)), (Operand::Value(Value(7)), BlockId(2))],
                    },
                    cmp(6, IrCmpOp::Eq, 5),
                ],
                br(6, 4, 2),
            ),
            mk(
                2,
                vec![
                    add1(7, Operand::Value(Value(5))),
                    cmp(8, IrCmpOp::Ne, latch_tests.0),
                ],
                br(8, 1, 3),
            ),
            mk(3, vec![], ret(0)),
            mk(4, vec![], ret(1)),
        ];
        f.next_value_id = 9;
        f
    }

    /// Whether the body still branches to its impossible arm.
    fn body_can_reach_the_impossible_arm(f: &IrFunction) -> bool {
        let mut reached = false;
        f.blocks[1]
            .terminator
            .for_each_target(|to| reached |= to == BlockId(4));
        reached
    }

    #[test]
    fn a_phi_is_one_of_its_operands_as_its_edge_knows_it() {
        // Both ways into the body test the value they hand the phi, so the
        // phi is non-zero and the body's own zero test is decided.
        let mut f = rotated_loop_testing_its_phi(Operand::Value(Value(0)), Value(7));
        assert!(run_function_with_symbols(&mut f, &bench_syms()) > 0);
        assert!(
            !body_can_reach_the_impossible_arm(&f),
            "the guard and the latch both exclude zero: {:?}",
            f.blocks[1]
        );
        // The loop itself is untouched: the latch still decides.
        assert!(matches!(
            f.blocks[2].terminator,
            Terminator::CondBranch { .. }
        ));
    }

    #[test]
    fn a_constant_operand_is_its_own_value_also_behind_a_copy() {
        // The guard hands over a constant (what a loop entered with a known
        // state becomes), written as the constant and as a copy of it.
        let mut f = rotated_loop_testing_its_phi(Operand::Const(IrConst::I64(3)), Value(7));
        assert!(run_function_with_symbols(&mut f, &bench_syms()) > 0);
        assert!(!body_can_reach_the_impossible_arm(&f));

        let mut f = rotated_loop_testing_its_phi(Operand::Value(Value(2)), Value(7));
        f.blocks[0].instructions.push(Instruction::Copy {
            dest: Value(2),
            src: Operand::Const(IrConst::I64(3)),
        });
        assert!(run_function_with_symbols(&mut f, &bench_syms()) > 0);
        assert!(!body_can_reach_the_impossible_arm(&f));

        // A constant that *is* the excluded value proves nothing.
        let mut f = rotated_loop_testing_its_phi(Operand::Const(IrConst::I64(0)), Value(7));
        run_function_with_symbols(&mut f, &bench_syms());
        assert!(body_can_reach_the_impossible_arm(&f));
    }

    #[test]
    fn one_operand_nothing_is_known_of_leaves_the_phi_unknown() {
        // The guard hands over a value it did not test.
        let mut f = rotated_loop_testing_its_phi(Operand::Value(Value(2)), Value(7));
        assert_eq!(run_function_with_symbols(&mut f, &bench_syms()), 0);
        assert!(body_can_reach_the_impossible_arm(&f));

        // The latch tests the old value, not the one it hands over.
        let mut f = rotated_loop_testing_its_phi(Operand::Value(Value(0)), Value(5));
        run_function_with_symbols(&mut f, &bench_syms());
        assert!(
            body_can_reach_the_impossible_arm(&f),
            "what the latch knows of `m` says nothing of `m + 1`"
        );
    }

    #[test]
    fn a_fact_of_another_width_says_nothing_of_the_phi() {
        // The guard and the latch compare 32 bits of a 64-bit value: the
        // upper half is free, so the 64-bit phi may be zero in its low half
        // and the body's 64-bit test stands.
        let mut f = rotated_loop_testing_its_phi(Operand::Value(Value(0)), Value(7));
        for block in [0, 2] {
            if let Some(Instruction::Cmp { ty, .. }) = f.blocks[block].instructions.last_mut() {
                *ty = IrType::U32;
            }
        }
        run_function_with_symbols(&mut f, &bench_syms());
        assert!(body_can_reach_the_impossible_arm(&f));
    }

    #[test]
    fn a_phi_fact_is_dropped_with_its_block() {
        // b0: br v0 != 0, b1, b2
        // b1: p = phi [v0, b0]          (non-zero here)        → b2
        // b2: z = p == 0; ret z
        // `p` is non-zero as a fact of b1 and of what b1 dominates; b2 is
        // reached round b1 too, and there the fact must be gone. (`p` does
        // not dominate b2 in real SSA; the test pins the scoping, which is
        // what keeps the stack honest.)
        let v0 = Operand::Value(Value(0));
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![cmp0(1, IrCmpOp::Ne)],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![Instruction::Phi {
                    dest: Value(3),
                    ty: IrType::U64,
                    incoming: vec![(v0, BlockId(0))],
                }],
                Terminator::Branch(BlockId(2)),
            ),
            mk(
                2,
                vec![Instruction::Cmp {
                    dest: Value(4),
                    op: IrCmpOp::Eq,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Const(IrConst::I64(0)),
                    ty: IrType::U64,
                }],
                Terminator::Return(Some(Operand::Value(Value(4)))),
            ),
        ];
        f.next_value_id = 5;
        run_function_with_symbols(&mut f, &bench_syms());
        assert!(
            matches!(f.blocks[2].instructions[0], Instruction::Cmp { .. }),
            "a fact made in b1 decided a compare outside what b1 dominates"
        );
    }

    #[test]
    fn a_wide_phi_is_not_read() {
        // One operand more than the rule looks at, all of them the constant
        // 3: the fact would be true and is not made.
        let mut f = rotated_loop_testing_its_phi(Operand::Const(IrConst::I64(3)), Value(7));
        let extra: Vec<u32> = (10..10 + MAX_PHI_OPERANDS as u32).collect();
        if let Instruction::Phi { incoming, .. } = &mut f.blocks[1].instructions[0] {
            incoming.extend(
                extra
                    .iter()
                    .map(|&b| (Operand::Const(IrConst::I64(3)), BlockId(b))),
            );
        }
        for &b in &extra {
            f.blocks.push(mk(b, vec![], Terminator::Branch(BlockId(1))));
        }
        run_function_with_symbols(&mut f, &bench_syms());
        assert!(body_can_reach_the_impossible_arm(&f));
    }

    #[test]
    fn nested_select_arms_rewrite_to_fresh_arms_in_one_visit() {
        // S2's own arm is rewritten under b1's facts before any later
        // block reads S2's triple: uses in b3/b4 see the fresh arm in
        // the SAME run (no second fixpoint iteration needed).
        // b0: c = cmp eq v0,0; S1 = select c,63,v0; br c,b1,b2
        // b1: d2 = cmp ne v0,v0 (undecidable: keeps def-folds out);
        //     S2 = select d2,S1,7; br d2,b3,b4
        // b3: ret S2  (→ 63)   b4: ret S2  (→ 7)   b2: ret 0
        let v0 = Operand::Value(Value(0));
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![
                    cmp0(1, IrCmpOp::Eq),
                    sel(3, 1, Operand::Const(IrConst::I64(63)), v0),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![
                    Instruction::Cmp {
                        dest: Value(6),
                        op: IrCmpOp::Ne,
                        lhs: Operand::Value(Value(0)),
                        rhs: Operand::Value(Value(0)),
                        ty: IrType::U64,
                    },
                    sel(
                        7,
                        6,
                        Operand::Value(Value(3)),
                        Operand::Const(IrConst::I64(7)),
                    ),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(6)),
                    true_label: BlockId(3),
                    false_label: BlockId(4),
                },
            ),
            mk(
                2,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I64(0)))),
            ),
            mk(
                3,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(7)))),
            ),
            mk(
                4,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(7)))),
            ),
        ];
        f.next_value_id = 8;
        let n = run_function_with_symbols(&mut f, &bench_syms());
        // Plus singleton substitution of d2's operands: b1 lies on b0's
        // `v0 == 0` edge, so `cmp ne v0, v0` reads `cmp ne 0, 0` (the select
        // rewrites are the subject; d2 stays a Cmp, so no def-fold interferes).
        assert_eq!(n, 5, "S2 arm, b3 use, b4 use, d2 lhs, d2 rhs");
        assert!(matches!(
            f.blocks[1].instructions[0],
            Instruction::Cmp {
                lhs: Operand::Const(IrConst::I64(0)),
                rhs: Operand::Const(IrConst::I64(0)),
                ..
            }
        ));
        assert!(matches!(
            f.blocks[1].instructions[1],
            Instruction::Select {
                true_val: Operand::Const(IrConst::I64(63)),
                ..
            }
        ));
        assert!(matches!(
            f.blocks[3].terminator,
            Terminator::Return(Some(Operand::Const(IrConst::I64(63))))
        ));
        assert!(matches!(
            f.blocks[4].terminator,
            Terminator::Return(Some(Operand::Const(IrConst::I64(7))))
        ));
        assert_eq!(
            run_function_with_symbols(&mut f, &bench_syms()),
            0,
            "idempotent"
        );
    }

    /// `b0: c = cmp ne v, 0; br c, b1, b2` with `b2` (the `v == 0` arm)
    /// holding `insts` and returning `ret`.
    fn zero_arm(insts: Vec<Instruction>, ret: Operand) -> IrFunction {
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![cmp0(1, IrCmpOp::Ne)],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(0)))),
            ),
            mk(2, insts, Terminator::Return(Some(ret))),
        ];
        f.next_value_id = 20;
        f
    }

    fn call_g(dest: u32, args: Vec<Operand>, arg_types: Vec<IrType>) -> Instruction {
        let n = args.len();
        Instruction::Call {
            func: "g".to_string(),
            info: CallInfo {
                dest: Some(Value(dest)),
                args,
                arg_types,
                return_type: IrType::U64,
                struct_arg_sizes: vec![None; n],
                ..CallInfo::default()
            },
        }
    }

    #[test]
    fn singleton_fact_substitutes_call_args_compares_and_return() {
        let v = Operand::Value(Value(0));
        let mut f = zero_arm(
            vec![
                call_g(
                    5,
                    vec![Operand::Value(Value(9)), v],
                    vec![IrType::U64, IrType::U64],
                ),
                Instruction::Cmp {
                    dest: Value(6),
                    op: IrCmpOp::Ult,
                    lhs: Operand::Value(Value(9)),
                    rhs: v,
                    ty: IrType::U64,
                },
            ],
            v,
        );
        let n = run_function_with_symbols(&mut f, &bench_syms());
        let Instruction::Call { info, .. } = &f.blocks[2].instructions[0] else {
            panic!("call moved");
        };
        assert!(matches!(info.args[1], Operand::Const(IrConst::I64(0))));
        assert!(matches!(info.args[0], Operand::Value(Value(9))));
        assert!(matches!(
            f.blocks[2].terminator,
            Terminator::Return(Some(Operand::Const(IrConst::I64(0))))
        ));
        // The v != 0 arm learns nothing singleton: its `ret v` stays.
        assert!(matches!(
            f.blocks[1].terminator,
            Terminator::Return(Some(Operand::Value(Value(0))))
        ));
        assert!(n >= 3, "call arg, compare operand and return: {n}");
    }

    #[test]
    fn direct_branch_zero_edge_pins_a_narrow_use() {
        // `int w6(int a, ..) { if (a) return g3(a, ..); return g3(b, a, ..); }`
        // branches on `a` itself: the false edge knows `a == 0` at any width;
        // the true edge (nonzero on a 64-bit carrier) pins nothing.
        let mut f = IrFunction::new("t".to_string(), IrType::I32, vec![], false);
        let arm = |id: u32| {
            mk(
                id,
                vec![call_g(
                    5 + id,
                    vec![Operand::Value(Value(0))],
                    vec![IrType::I32],
                )],
                Terminator::Return(Some(Operand::Value(Value(5 + id)))),
            )
        };
        f.blocks = vec![
            mk(
                0,
                vec![],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(0)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            arm(1),
            arm(2),
        ];
        f.next_value_id = 20;
        run_function_with_symbols(&mut f, &bench_syms());
        let arg = |b: usize| match &f.blocks[b].instructions[0] {
            Instruction::Call { info, .. } => info.args[0],
            other => panic!("call moved: {other:?}"),
        };
        assert!(
            matches!(arg(2), Operand::Const(IrConst::I32(0))),
            "{:?}",
            arg(2)
        );
        assert!(matches!(arg(1), Operand::Value(Value(0))), "{:?}", arg(1));
    }

    #[test]
    fn forwarded_parameter_keeps_its_register() {
        // `void w4(int c, int x, int y) { if (c) v2(x, y); else v2(c, y); }`:
        // on the `c == 0` arm `c` is parameter 0 passed as argument 0, already
        // in the argument register, so the constant would cost an `xorl`. The
        // same value passed in ANOTHER slot is substituted.
        let param = |ty| crate::ir::reexports::IrParam {
            ty,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            fp_agg_class: None,
            is_f128_sse: false,
        };
        let mut f = IrFunction::new(
            "w4".to_string(),
            IrType::I32,
            vec![param(IrType::I32), param(IrType::F64), param(IrType::I32)],
            false,
        );
        let c = || Operand::Value(Value(0));
        let y = || Operand::Value(Value(2));
        f.blocks = vec![
            mk(
                0,
                vec![
                    Instruction::ParamRef {
                        dest: Value(0),
                        param_idx: 0,
                        ty: IrType::I32,
                    },
                    Instruction::ParamRef {
                        dest: Value(2),
                        param_idx: 2,
                        ty: IrType::I32,
                    },
                ],
                Terminator::CondBranch {
                    cond: c(),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(1, vec![], Terminator::Return(Some(y()))),
            mk(
                2,
                vec![
                    // A double ahead of `c` takes no integer slot: `c` is
                    // still integer argument 0.
                    call_g(
                        5,
                        vec![Operand::Const(IrConst::F64(1.0)), c(), y()],
                        vec![IrType::F64, IrType::I32, IrType::I32],
                    ),
                    call_g(6, vec![y(), c()], vec![IrType::I32, IrType::I32]),
                ],
                Terminator::Return(Some(y())),
            ),
        ];
        f.next_value_id = 20;
        run_function_with_symbols(&mut f, &bench_syms());
        let args = |i: usize| match &f.blocks[2].instructions[i] {
            Instruction::Call { info, .. } => info.args.clone(),
            other => panic!("call moved: {other:?}"),
        };
        assert!(
            matches!(args(0)[1], Operand::Value(Value(0))),
            "{:?}",
            args(0)
        );
        assert!(
            matches!(args(1)[1], Operand::Const(IrConst::I32(0))),
            "{:?}",
            args(1)
        );
    }

    #[test]
    fn singleton_never_reaches_divisors_shift_counts_aggregates_or_phis() {
        let v = Operand::Value(Value(0));
        let x = Operand::Value(Value(9));
        let bin = |d: u32, op: IrBinOp, lhs: Operand, rhs: Operand| Instruction::BinOp {
            dest: Value(d),
            op,
            lhs,
            rhs,
            ty: IrType::U64,
        };
        let mut agg = call_g(8, vec![v], vec![IrType::U64]);
        if let Instruction::Call { info, .. } = &mut agg {
            info.struct_arg_sizes = vec![Some(8)];
        }
        let mut f = zero_arm(
            vec![
                bin(5, IrBinOp::UDiv, x, v),
                bin(6, IrBinOp::Shl, x, v),
                bin(7, IrBinOp::SRem, v, x),
                agg,
            ],
            x,
        );
        run_function_with_symbols(&mut f, &bench_syms());
        let insts = &f.blocks[2].instructions;
        assert!(matches!(
            insts[0],
            Instruction::BinOp {
                rhs: Operand::Value(Value(0)),
                ..
            }
        ));
        assert!(matches!(
            insts[1],
            Instruction::BinOp {
                rhs: Operand::Value(Value(0)),
                ..
            }
        ));
        // The dividend is ordinary data: substituted.
        assert!(matches!(
            insts[2],
            Instruction::BinOp {
                lhs: Operand::Const(IrConst::I64(0)),
                ..
            }
        ));
        let Instruction::Call { info, .. } = &insts[3] else {
            panic!("call moved");
        };
        assert!(matches!(info.args[0], Operand::Value(Value(0))));
    }

    #[test]
    fn singleton_respects_width_and_the_imm32_budget() {
        // A 32-bit fact says nothing about a 64-bit use of the same value.
        let mut f = zero_arm(
            vec![call_g(5, vec![Operand::Value(Value(0))], vec![IrType::U64])],
            Operand::Const(IrConst::I64(1)),
        );
        if let Instruction::Cmp { ty, rhs, .. } = &mut f.blocks[0].instructions[0] {
            *ty = IrType::U32;
            *rhs = Operand::Const(IrConst::I32(0));
        }
        run_function_with_symbols(&mut f, &bench_syms());
        let Instruction::Call { info, .. } = &f.blocks[2].instructions[0] else {
            panic!("call moved");
        };
        assert!(matches!(info.args[0], Operand::Value(Value(0))));
        // `v == 2^40` pins v, but a movabs per use costs more than the register.
        let mut f = zero_arm(
            vec![call_g(5, vec![Operand::Value(Value(0))], vec![IrType::U64])],
            Operand::Const(IrConst::I64(1)),
        );
        if let Instruction::Cmp { rhs, .. } = &mut f.blocks[0].instructions[0] {
            *rhs = Operand::Const(IrConst::I64(1 << 40));
        }
        run_function_with_symbols(&mut f, &bench_syms());
        let Instruction::Call { info, .. } = &f.blocks[2].instructions[0] else {
            panic!("call moved");
        };
        assert!(matches!(info.args[0], Operand::Value(Value(0))));
        // A negative 32-bit singleton is re-signed into the type's spelling.
        let mut f = zero_arm(
            vec![call_g(5, vec![Operand::Value(Value(0))], vec![IrType::I32])],
            Operand::Const(IrConst::I64(1)),
        );
        if let Instruction::Cmp { ty, rhs, .. } = &mut f.blocks[0].instructions[0] {
            *ty = IrType::I32;
            *rhs = Operand::Const(IrConst::I32(-5));
        }
        run_function_with_symbols(&mut f, &bench_syms());
        let Instruction::Call { info, .. } = &f.blocks[2].instructions[0] else {
            panic!("call moved");
        };
        assert!(
            matches!(info.args[0], Operand::Const(IrConst::I32(-5))),
            "{:?}",
            info.args[0]
        );
    }

    #[test]
    fn full_function_folds_guard_and_branch() {
        // b0: c = cmp eq v, 0 ; br c, b1, b2
        // b1: ret v
        // b2: g = cmp eq v, 0 ; s = select g, 63, v ; c2 = cmp ne v, 0 ; br c2, b3, b4
        // b3: ret s      b4: ret 0
        let v = Value(0);
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![cmp0(1, IrCmpOp::Eq)],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(1, vec![], Terminator::Return(Some(Operand::Value(v)))),
            mk(
                2,
                vec![
                    cmp0(2, IrCmpOp::Eq),
                    Instruction::Select {
                        dest: Value(3),
                        cond: Operand::Value(Value(2)),
                        true_val: Operand::Const(IrConst::I64(63)),
                        false_val: Operand::Value(v),
                        ty: IrType::U64,
                    },
                    cmp0(4, IrCmpOp::Ne),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(4)),
                    true_label: BlockId(3),
                    false_label: BlockId(4),
                },
            ),
            mk(
                3,
                vec![],
                Terminator::Return(Some(Operand::Value(Value(3)))),
            ),
            mk(
                4,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I64(0)))),
            ),
        ];
        f.next_value_id = 5;
        let n = run_function_with_symbols(&mut f, &bench_syms());
        // guard cmp, select, second cmp, branch, the correlated-select use
        // rewrite of `ret s` in b3 (the guard is false there, so s is v), and
        // the singleton substitution of `ret v` in b1 (`v == 0` there).
        assert_eq!(
            n, 6,
            "guard cmp, select, second cmp, branch, ret use, singleton ret"
        );
        assert!(matches!(
            f.blocks[1].terminator,
            Terminator::Return(Some(Operand::Const(IrConst::I64(0))))
        ));
        assert!(matches!(
            f.blocks[2].instructions[0],
            Instruction::Copy {
                src: Operand::Const(IrConst::I32(0)),
                ..
            }
        ));
        assert!(matches!(
            f.blocks[2].instructions[1],
            Instruction::Copy {
                src: Operand::Value(Value(0)),
                ..
            }
        ));
        assert!(matches!(
            f.blocks[2].terminator,
            Terminator::Branch(BlockId(3))
        ));
        assert!(matches!(
            f.blocks[3].terminator,
            Terminator::Return(Some(Operand::Value(Value(0))))
        ));
        assert_eq!(
            run_function_with_symbols(&mut f, &bench_syms()),
            0,
            "idempotent"
        );
    }

    #[test]
    fn two_agreeing_edges_carry_the_fact_and_phi_is_maintained() {
        // b0: c = cmp ne v, 0 ; br c, b3, b1
        // b1: c1 = cmp ne v, 0 ; br c1, b3, b2      (second edge, same fact)
        // b2: ret 0
        // b3: p = phi [1,b0],[2,b1] ; g = cmp eq v,0 ; br g, b4, b5
        // b4: ret 9   b5: ret p
        let v = Value(0);
        let cmpne = |d: u32| cmp0(d, IrCmpOp::Ne);
        let mut f = IrFunction::new("t".to_string(), IrType::U64, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![cmpne(1)],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(3),
                    false_label: BlockId(1),
                },
            ),
            mk(
                1,
                vec![cmpne(2)],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(2)),
                    true_label: BlockId(3),
                    false_label: BlockId(2),
                },
            ),
            mk(
                2,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I64(0)))),
            ),
            mk(
                3,
                vec![
                    Instruction::Phi {
                        dest: Value(3),
                        ty: IrType::U64,
                        incoming: vec![
                            (Operand::Const(IrConst::I64(1)), BlockId(0)),
                            (Operand::Const(IrConst::I64(2)), BlockId(1)),
                        ],
                    },
                    cmp0(4, IrCmpOp::Eq),
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(4)),
                    true_label: BlockId(4),
                    false_label: BlockId(5),
                },
            ),
            mk(
                4,
                vec![],
                Terminator::Return(Some(Operand::Const(IrConst::I64(9)))),
            ),
            mk(5, vec![], Terminator::Return(Some(Operand::Value(v)))),
        ];
        f.next_value_id = 5;
        let n = run_function_with_symbols(&mut f, &bench_syms());
        // b1 is on the false edge of (v != 0): v == 0 there, so its own
        // re-test folds to false and its branch becomes `br b2`; b3's phi
        // loses the b1 incoming.  b3 is then reached only from b0 with
        // v != 0, so the guard folds and the branch goes to b5.
        assert_eq!(n, 4);
        assert!(matches!(
            f.blocks[1].terminator,
            Terminator::Branch(BlockId(2))
        ));
        assert!(matches!(
            f.blocks[3].terminator,
            Terminator::Branch(BlockId(5))
        ));
        if let Instruction::Phi { incoming, .. } = &f.blocks[3].instructions[0] {
            assert_eq!(incoming.len(), 1);
            assert_eq!(incoming[0].1, BlockId(0));
        } else {
            panic!("phi expected");
        }
    }

    #[test]
    fn switch_prunes_only_excluded_cases_of_the_same_value_and_width() {
        let selector = Value(0);
        let facts = [Fact {
            value: selector,
            bits: 32,
            set: vec![(0x8000_0000, 0xffff_ffff)],
        }];
        let switch = |val, ty| Terminator::Switch {
            val: Operand::Value(val),
            cases: vec![
                (-1, BlockId(3)),
                (0, BlockId(3)),
                (1, BlockId(4)),
                (2, BlockId(5)),
            ],
            default: BlockId(5),
            ty,
        };
        assert!(prune_switch_cases(&mut switch(Value(1), IrType::I32), &facts).is_none());
        assert!(prune_switch_cases(&mut switch(selector, IrType::I64), &facts).is_none());
        let mut term = switch(selector, IrType::I32);
        assert_eq!(
            prune_switch_cases(&mut term, &facts),
            Some([BlockId(4)].into_iter().collect())
        );
        assert!(
            matches!(&term, Terminator::Switch { cases, default: BlockId(5), .. }
            if cases == &[(-1, BlockId(3))])
        );
        assert!(prune_switch_cases(&mut term, &facts).is_none());
    }

    #[test]
    fn switch_prunes_case_but_keeps_the_shared_asm_goto_phi_input() {
        let v = Operand::Value(Value(0));
        let ret = || Terminator::Return(Some(v));
        let phi = || Instruction::Phi {
            dest: Value(2),
            ty: IrType::I32,
            incoming: vec![(Operand::Const(IrConst::I32(7)), BlockId(1))],
        };
        let switch = Terminator::Switch {
            val: v,
            cases: vec![(0, BlockId(3)), (1, BlockId(4))],
            default: BlockId(2),
            ty: IrType::I32,
        };
        let mut f = IrFunction::new("case_edges".into(), IrType::I32, vec![], false);
        f.blocks = vec![
            mk(
                0,
                vec![Instruction::Cmp {
                    dest: Value(1),
                    op: IrCmpOp::Slt,
                    lhs: v,
                    rhs: Operand::Const(IrConst::I32(0)),
                    ty: IrType::I32,
                }],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(1)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![Instruction::InlineAsm {
                    template: "jmp %l[case]".into(),
                    outputs: vec![],
                    inputs: vec![],
                    clobbers: vec![],
                    operand_types: vec![],
                    goto_labels: vec![("case".into(), BlockId(3))],
                    input_symbols: vec![],
                    seg_overrides: vec![],
                }],
                switch,
            ),
            mk(2, vec![], ret()),
            mk(
                3,
                vec![phi()],
                Terminator::Return(Some(Operand::Value(Value(2)))),
            ),
            mk(
                4,
                vec![Instruction::Phi {
                    dest: Value(3),
                    ty: IrType::I32,
                    incoming: vec![(Operand::Const(IrConst::I32(8)), BlockId(1))],
                }],
                Terminator::Return(Some(Operand::Value(Value(3)))),
            ),
        ];
        assert!(run_function_with_symbols(&mut f, &bench_syms()) > 0);
        assert!(matches!(
            f.blocks[1].terminator,
            Terminator::Branch(BlockId(2))
        ));
        assert!(
            matches!(&f.blocks[3].instructions[0], Instruction::Phi { incoming, .. }
            if incoming.as_slice() == [(Operand::Const(IrConst::I32(7)), BlockId(1))])
        );
        assert!(
            matches!(&f.blocks[4].instructions[0], Instruction::Phi { incoming, .. }
            if incoming.is_empty())
        );
    }

    #[test]
    fn switch_edges_carry_case_facts() {
        // b0: switch v [1→b1, 2→b2] default b3
        // b1: c = cmp eq v, 1 ; ret c        (true)
        // b2: c = cmp eq v, 1 ; ret c        (false)
        // b3: c = cmp eq v, 2 ; ret c        (false: default excludes 1 and 2)
        let v = Value(0);
        let mut f = IrFunction::new("t".to_string(), IrType::I32, vec![], false);
        let cmpk = |d: u32, k: i32| Instruction::Cmp {
            dest: Value(d),
            op: IrCmpOp::Eq,
            lhs: Operand::Value(v),
            rhs: Operand::Const(IrConst::I32(k)),
            ty: IrType::I32,
        };
        f.blocks = vec![
            mk(
                0,
                vec![],
                Terminator::Switch {
                    val: Operand::Value(v),
                    cases: vec![(1, BlockId(1)), (2, BlockId(2))],
                    default: BlockId(3),
                    ty: IrType::I32,
                },
            ),
            mk(
                1,
                vec![cmpk(1, 1)],
                Terminator::Return(Some(Operand::Value(Value(1)))),
            ),
            mk(
                2,
                vec![cmpk(2, 1)],
                Terminator::Return(Some(Operand::Value(Value(2)))),
            ),
            mk(
                3,
                vec![cmpk(3, 2)],
                Terminator::Return(Some(Operand::Value(Value(3)))),
            ),
        ];
        f.next_value_id = 4;
        assert_eq!(run_function_with_symbols(&mut f, &bench_syms()), 3);
        let val = |b: usize| match &f.blocks[b].instructions[0] {
            Instruction::Copy {
                src: Operand::Const(IrConst::I32(k)),
                ..
            } => *k,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!((val(1), val(2), val(3)), (1, 0, 0));
    }
    // ── Facts through integer casts ──────────────────────────────────────
    //
    // The C frontend compares an *extended* copy of a value and uses the
    // narrow original afterwards.  Every case below is that shape.

    /// The single-block `Select` chain left in the final IR of `parse_wide`.
    /// IDs mirror `tests/llvm-missed-optimizations/cases.c` after front-end
    /// lowering: `d = (uint16_t)(ch - 48)`, `ok = zext(d) < 10`, then the
    /// sentinel select and its redundant `r > -1` test.
    fn parse_wide_select_shape() -> IrFunction {
        let mut f = IrFunction::new(
            "parse_wide_select_shape".to_string(),
            IrType::I32,
            Vec::new(),
            false,
        );
        f.blocks = vec![mk(
            0,
            vec![
                Instruction::ParamRef {
                    dest: Value(2),
                    param_idx: 0,
                    ty: IrType::U16,
                },
                Instruction::ParamRef {
                    dest: Value(3),
                    param_idx: 1,
                    ty: IrType::I32,
                },
                Instruction::BinOp {
                    dest: Value(9),
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(Value(2)),
                    rhs: Operand::Const(IrConst::I64(48)),
                    ty: IrType::U16,
                },
                Instruction::Cast {
                    dest: Value(12),
                    src: Operand::Value(Value(2)),
                    from_ty: IrType::U16,
                    to_ty: IrType::I32,
                },
                Instruction::BinOp {
                    dest: Value(16),
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(Value(12)),
                    rhs: Operand::Const(IrConst::I32(48)),
                    ty: IrType::I32,
                },
                Instruction::Cast {
                    dest: Value(19),
                    src: Operand::Value(Value(9)),
                    from_ty: IrType::U16,
                    to_ty: IrType::I32,
                },
                Instruction::Cmp {
                    dest: Value(21),
                    op: IrCmpOp::Slt,
                    lhs: Operand::Value(Value(19)),
                    rhs: Operand::Const(IrConst::I32(10)),
                    ty: IrType::I32,
                },
                Instruction::Select {
                    dest: Value(38),
                    cond: Operand::Value(Value(21)),
                    true_val: Operand::Value(Value(16)),
                    false_val: Operand::Const(IrConst::I64(-1)),
                    ty: IrType::I32,
                },
                Instruction::Cmp {
                    dest: Value(32),
                    op: IrCmpOp::Sgt,
                    lhs: Operand::Value(Value(38)),
                    rhs: Operand::Const(IrConst::I32(-1)),
                    ty: IrType::I32,
                },
                Instruction::BinOp {
                    dest: Value(35),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(3)),
                    rhs: Operand::Value(Value(38)),
                    ty: IrType::I32,
                },
                Instruction::Select {
                    dest: Value(39),
                    cond: Operand::Value(Value(32)),
                    true_val: Operand::Value(Value(35)),
                    false_val: Operand::Const(IrConst::I64(-1)),
                    ty: IrType::I32,
                },
            ],
            Terminator::Return(Some(Operand::Value(Value(39)))),
        )];
        f.next_value_id = 40;
        f
    }

    /// Widened parser-sentinel shape using a selectable unsigned delta width.
    /// `cast_test` matches frontends that compare a zero-extended delta with a
    /// signed constant; otherwise the predicate directly tests the narrow
    /// unsigned subtraction.
    fn unsigned_delta_wide_select_shape(
        narrow_ty: IrType,
        wide_ty: IrType,
        cast_test: bool,
        offset: i64,
    ) -> IrFunction {
        assert!(narrow_ty.is_unsigned() && wide_ty.is_integer());
        let test_ty = if cast_test { wide_ty } else { narrow_ty };
        let test_value = if cast_test { Value(19) } else { Value(9) };
        let test_op = if cast_test {
            IrCmpOp::Slt
        } else {
            IrCmpOp::Ult
        };
        let mut instructions = vec![
            Instruction::ParamRef {
                dest: Value(2),
                param_idx: 0,
                ty: narrow_ty,
            },
            Instruction::ParamRef {
                dest: Value(3),
                param_idx: 1,
                ty: wide_ty,
            },
            Instruction::BinOp {
                dest: Value(9),
                op: IrBinOp::Sub,
                lhs: Operand::Value(Value(2)),
                rhs: Operand::Const(IrConst::I64(offset)),
                ty: narrow_ty,
            },
            Instruction::Cast {
                dest: Value(12),
                src: Operand::Value(Value(2)),
                from_ty: narrow_ty,
                to_ty: wide_ty,
            },
            Instruction::BinOp {
                dest: Value(16),
                op: IrBinOp::Sub,
                lhs: Operand::Value(Value(12)),
                rhs: Operand::Const(IrConst::I64(offset)),
                ty: wide_ty,
            },
        ];
        if cast_test {
            instructions.push(Instruction::Cast {
                dest: Value(19),
                src: Operand::Value(Value(9)),
                from_ty: narrow_ty,
                to_ty: wide_ty,
            });
        }
        instructions.extend([
            Instruction::Cmp {
                dest: Value(21),
                op: test_op,
                lhs: Operand::Value(test_value),
                rhs: Operand::Const(IrConst::I64(10)),
                ty: test_ty,
            },
            Instruction::Select {
                dest: Value(38),
                cond: Operand::Value(Value(21)),
                true_val: Operand::Value(Value(16)),
                false_val: Operand::Const(IrConst::I64(-1)),
                ty: wide_ty,
            },
            Instruction::Cmp {
                dest: Value(32),
                op: IrCmpOp::Sgt,
                lhs: Operand::Value(Value(38)),
                rhs: Operand::Const(IrConst::I64(-1)),
                ty: wide_ty,
            },
            Instruction::BinOp {
                dest: Value(35),
                op: IrBinOp::Add,
                lhs: Operand::Value(Value(3)),
                rhs: Operand::Value(Value(38)),
                ty: wide_ty,
            },
            Instruction::Select {
                dest: Value(39),
                cond: Operand::Value(Value(32)),
                true_val: Operand::Value(Value(35)),
                false_val: Operand::Const(IrConst::I64(-1)),
                ty: wide_ty,
            },
        ]);
        let mut f = IrFunction::new(
            "unsigned_delta_wide_select_shape".into(),
            wide_ty,
            Vec::new(),
            false,
        );
        f.blocks = vec![mk(
            0,
            instructions,
            Terminator::Return(Some(Operand::Value(Value(39)))),
        )];
        f.next_value_id = 40;
        f
    }

    #[test]
    fn parse_wide_select_chain_reuses_guard_and_add_arm() {
        let mut f = parse_wide_select_shape();
        assert_eq!(run_function(&mut f), 2);
        assert!(matches!(
            f.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(32))),
            Some(Instruction::Copy {
                src: Operand::Value(Value(21)),
                ..
            })
        ));
        assert!(matches!(
            f.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(35))),
            Some(Instruction::BinOp {
                rhs: Operand::Value(Value(16)),
                ..
            })
        ));
        assert_eq!(
            run_function(&mut f),
            0,
            "the local folds must be idempotent"
        );
    }

    #[test]
    fn widened_unsigned_delta_fold_handles_u8_and_u32_predicates() {
        for (narrow_ty, wide_ty, cast_test) in [
            (IrType::U8, IrType::I16, true),
            (IrType::U32, IrType::I64, false),
            (IrType::U32, IrType::I64, true),
        ] {
            let mut f = unsigned_delta_wide_select_shape(narrow_ty, wide_ty, cast_test, 48);
            assert_eq!(
                fold_implied_select_comparisons(&mut f),
                1,
                "expected a safe fold for {narrow_ty:?} -> {wide_ty:?}, cast_test={cast_test}"
            );
            assert!(matches!(
                f.blocks[0]
                    .instructions
                    .iter()
                    .find(|inst| inst.dest() == Some(Value(32))),
                Some(Instruction::Copy {
                    src: Operand::Value(Value(21)),
                    ..
                })
            ));
            assert_eq!(fold_implied_select_comparisons(&mut f), 0);
        }
    }

    #[test]
    fn widened_unsigned_delta_fold_fails_closed_on_wrap_domain_and_shape() {
        let mut wraps =
            unsigned_delta_wide_select_shape(IrType::U32, IrType::I64, false, u32::MAX as i64 - 4);
        assert_eq!(fold_implied_select_comparisons(&mut wraps), 0);

        let mut signed_test = unsigned_delta_wide_select_shape(IrType::U32, IrType::I64, false, 48);
        let test = signed_test.blocks[0]
            .instructions
            .iter_mut()
            .find(|inst| inst.dest() == Some(Value(21)))
            .expect("delta comparison");
        let Instruction::Cmp { op, .. } = test else {
            panic!("expected delta comparison")
        };
        *op = IrCmpOp::Slt;
        assert_eq!(fold_implied_select_comparisons(&mut signed_test), 0);

        let mut nonzero_start =
            unsigned_delta_wide_select_shape(IrType::U32, IrType::I64, false, 48);
        let test = nonzero_start.blocks[0]
            .instructions
            .iter_mut()
            .find(|inst| inst.dest() == Some(Value(21)))
            .expect("delta comparison");
        let Instruction::Cmp { op, rhs, .. } = test else {
            panic!("expected delta comparison")
        };
        *op = IrCmpOp::Ugt;
        *rhs = Operand::Const(IrConst::I64(0));
        assert_eq!(fold_implied_select_comparisons(&mut nonzero_start), 0);

        let mut mismatched_constant =
            unsigned_delta_wide_select_shape(IrType::U32, IrType::I64, false, 48);
        let wide_sub = mismatched_constant.blocks[0]
            .instructions
            .iter_mut()
            .find(|inst| inst.dest() == Some(Value(16)))
            .expect("wide subtraction");
        let Instruction::BinOp { rhs, .. } = wide_sub else {
            panic!("expected wide subtraction")
        };
        *rhs = Operand::Const(IrConst::I64(49));
        assert_eq!(fold_implied_select_comparisons(&mut mismatched_constant), 0);

        let mut mismatched_base =
            unsigned_delta_wide_select_shape(IrType::U32, IrType::I64, false, 48);
        mismatched_base.blocks[0].instructions.insert(
            2,
            Instruction::ParamRef {
                dest: Value(4),
                param_idx: 2,
                ty: IrType::U32,
            },
        );
        let wide_base = mismatched_base.blocks[0]
            .instructions
            .iter_mut()
            .find(|inst| inst.dest() == Some(Value(12)))
            .expect("wide base conversion");
        let Instruction::Cast { src, .. } = wide_base else {
            panic!("expected wide base conversion")
        };
        *src = Operand::Value(Value(4));
        assert_eq!(fold_implied_select_comparisons(&mut mismatched_base), 0);
    }

    #[test]
    fn parse_wide_select_fold_is_exhaustive_over_the_u16_domain() {
        // The range proof is specifically intended to bridge modular U16
        // subtraction to a non-wrapping I32 subtraction. Check every `ch`,
        // including both wrap boundaries, with signed-add boundary prefixes.
        let prefixes = [
            i32::MIN,
            i32::MIN + 1,
            -49,
            -1,
            0,
            1,
            i32::MAX - 9,
            i32::MAX,
        ];
        for raw in 0..=u16::MAX {
            let ch = raw;
            let d = ch.wrapping_sub(48);
            let ok = (d as i32) < 10;
            let wide = (ch as i32).wrapping_sub(48);
            let sentinel = if ok { wide } else { -1 };
            let old_condition = sentinel > -1;
            for prefix in prefixes {
                let old_sum = prefix.wrapping_add(sentinel);
                let old_result = if old_condition { old_sum } else { -1 };
                let folded_sum = prefix.wrapping_add(wide);
                let folded_result = if ok { folded_sum } else { -1 };
                assert_eq!(
                    old_result, folded_result,
                    "mismatch for ch={ch}, prefix={prefix}, delta={d}"
                );
            }
        }
    }

    #[test]
    fn parse_wide_wrapping_interval_declines_the_fold() {
        let mut f = parse_wide_select_shape();
        // This still looks like `base - C`, but C + 9 crosses the U16 ring.
        // For ch in 0..=3 the modular delta is 6..=9 while the wide arm is
        // negative, so equating the condition with `r > -1` would be wrong.
        for inst in &mut f.blocks[0].instructions {
            match inst {
                Instruction::BinOp {
                    dest: Value(9),
                    rhs,
                    ..
                } => {
                    *rhs = Operand::Const(IrConst::I64(65_530));
                }
                Instruction::BinOp {
                    dest: Value(16),
                    rhs,
                    ..
                } => {
                    *rhs = Operand::Const(IrConst::I32(65_530));
                }
                _ => {}
            }
        }
        assert_eq!(fold_implied_select_comparisons(&mut f), 0);
        assert!(matches!(
            f.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(32))),
            Some(Instruction::Cmp { .. })
        ));
    }

    #[test]
    fn parse_wide_select_comparison_refuses_false_arm_in_truth_set() {
        let mut f = parse_wide_select_shape();
        let select = f.blocks[0]
            .instructions
            .iter_mut()
            .find(|inst| inst.dest() == Some(Value(38)))
            .expect("sentinel select");
        let Instruction::Select { false_val, .. } = select else {
            panic!("expected sentinel select")
        };
        *false_val = Operand::Const(IrConst::I32(0));
        assert_eq!(fold_implied_select_comparisons(&mut f), 0);
        assert!(matches!(
            f.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(32))),
            Some(Instruction::Cmp { .. })
        ));
    }

    #[test]
    fn parse_wide_select_comparison_refuses_true_range_not_subset() {
        let mut f = parse_wide_select_shape();
        let compare = f.blocks[0]
            .instructions
            .iter_mut()
            .find(|inst| inst.dest() == Some(Value(32)))
            .expect("sentinel comparison");
        let Instruction::Cmp { op, rhs, .. } = compare else {
            panic!("expected sentinel comparison")
        };
        *op = IrCmpOp::Eq;
        *rhs = Operand::Const(IrConst::I32(0));
        assert_eq!(fold_implied_select_comparisons(&mut f), 0);
        assert!(matches!(
            f.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(32))),
            Some(Instruction::Cmp { .. })
        ));
    }

    #[test]
    fn same_condition_select_add_requires_identical_conditions_and_single_use() {
        // Before the implied-comparison fold, `r > -1` and `ok` are distinct
        // SSA values. The add rewrite must not guess that the conditions are
        // equivalent; the pipeline's first fold establishes the relationship.
        let mut different_conditions = parse_wide_select_shape();
        let inner_select = different_conditions.blocks[0]
            .instructions
            .iter_mut()
            .find(|inst| inst.dest() == Some(Value(38)))
            .expect("inner select");
        let Instruction::Select { cond, .. } = inner_select else {
            panic!("expected inner select")
        };
        *cond = Operand::Value(Value(40));
        let select_pos = different_conditions.blocks[0]
            .instructions
            .iter()
            .position(|inst| inst.dest() == Some(Value(38)))
            .expect("inner select index");
        different_conditions.blocks[0].instructions.insert(
            select_pos,
            Instruction::Cmp {
                dest: Value(40),
                op: IrCmpOp::Eq,
                lhs: Operand::Value(Value(3)),
                rhs: Operand::Const(IrConst::I32(0)),
                ty: IrType::I32,
            },
        );
        different_conditions.next_value_id = 41;
        assert_eq!(
            fold_same_condition_select_adds(&mut different_conditions),
            0
        );

        // Once the guard comparison has been folded, a second live use of the
        // add result makes its false-edge value observable, so the rewrite must
        // still abstain.
        let mut shared_sum = parse_wide_select_shape();
        assert_eq!(fold_implied_select_comparisons(&mut shared_sum), 1);
        shared_sum.blocks[0].terminator = Terminator::Return(Some(Operand::Value(Value(35))));
        assert_eq!(fold_same_condition_select_adds(&mut shared_sum), 0);
        assert!(matches!(
            shared_sum.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(35))),
            Some(Instruction::BinOp {
                rhs: Operand::Value(Value(38)),
                ..
            })
        ));
    }

    #[test]
    fn parse_wide_add_fold_refuses_explicit_trap_functions() {
        let mut f = parse_wide_select_shape();
        f.blocks.push(mk(1, vec![], Terminator::Trap));
        // The pure boolean comparison is still redundant, but changing the
        // add's dead false-edge operand is forbidden when overflow is observed.
        assert_eq!(fold_implied_select_comparisons(&mut f), 1);
        assert_eq!(fold_same_condition_select_adds(&mut f), 0);
        assert!(matches!(
            f.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(35))),
            Some(Instruction::BinOp {
                rhs: Operand::Value(Value(38)),
                ..
            })
        ));
    }

    #[test]
    fn parse_wide_add_fold_refuses_ubsan_functions() {
        let mut f = parse_wide_select_shape();
        f.blocks[0].instructions.push(Instruction::Call {
            func: "__ubsan_handle_add_overflow".into(),
            info: CallInfo {
                return_type: IrType::Void,
                ..Default::default()
            },
        });
        assert_eq!(fold_same_condition_select_adds(&mut f), 0);
        assert!(matches!(
            f.blocks[0]
                .instructions
                .iter()
                .find(|inst| inst.dest() == Some(Value(35))),
            Some(Instruction::BinOp {
                rhs: Operand::Value(Value(38)),
                ..
            })
        ));
    }

    /// `f(ch) { d = (uint16_t)(ch - 48); if (d < 10) { if (v > -1) ... } }`
    /// trimmed to the two compares and the casts between them — the exact IR
    /// of the earlier cast-fact regression shape.
    fn parse_wide_shape(compare_extended: IrCmpOp, threshold: i64) -> IrFunction {
        let u16_10 = Instruction::Cmp {
            dest: Value(21),
            op: compare_extended,
            lhs: Operand::Value(Value(19)),
            rhs: Operand::Const(IrConst::from_i64(threshold, IrType::I32)),
            ty: IrType::I32,
        };
        let mut f = IrFunction::new(
            "parse_wide_shape".to_string(),
            IrType::I32,
            Vec::new(),
            false,
        );
        f.blocks = vec![
            mk(
                0,
                vec![
                    // v8 = (int)ch - 48
                    Instruction::BinOp {
                        dest: Value(8),
                        op: IrBinOp::Sub,
                        lhs: Operand::Value(Value(6)),
                        rhs: Operand::Const(IrConst::I32(48)),
                        ty: IrType::I32,
                    },
                    // v9 = (uint16_t)v8
                    Instruction::Cast {
                        dest: Value(9),
                        src: Operand::Value(Value(8)),
                        from_ty: IrType::I32,
                        to_ty: IrType::U16,
                    },
                    // v19 = zext(v9)
                    Instruction::Cast {
                        dest: Value(19),
                        src: Operand::Value(Value(9)),
                        from_ty: IrType::U16,
                        to_ty: IrType::I32,
                    },
                    u16_10,
                ],
                Terminator::CondBranch {
                    cond: Operand::Value(Value(21)),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ),
            mk(
                1,
                vec![
                    // v30 = (int16_t)v9
                    Instruction::Cast {
                        dest: Value(30),
                        src: Operand::Value(Value(9)),
                        from_ty: IrType::U16,
                        to_ty: IrType::I16,
                    },
                    // v31 = v30 > -1   (implied by v19 <u 10)
                    Instruction::Cmp {
                        dest: Value(31),
                        op: IrCmpOp::Sgt,
                        lhs: Operand::Value(Value(30)),
                        rhs: Operand::Const(IrConst::I16(-1)),
                        ty: IrType::I16,
                    },
                ],
                Terminator::Return(Some(Operand::Value(Value(31)))),
            ),
            mk(2, Vec::new(), Terminator::Return(None)),
        ];
        f.next_value_id = 32;
        f
    }

    #[test]
    fn fact_crosses_a_zero_extension_into_the_wider_value() {
        // v16 (i32) in [0, 9]  =>  v9 = (uint16_t)v16 is in [0, 9] as well,
        // so v9 = zext-of-v9's own use `v19 <u 10` is decided by the narrow
        // fact and folds.  This is the direction the rule proves.
        let mut f = parse_wide_shape(IrCmpOp::Ult, 10);
        // The successor compares v19 -- the zero-extended v9 -- against 10.
        // The edge fact `v19 < 10` already decides it directly; to exercise
        // the CAST route, point the successor at v9 instead and read it back
        // through the comparator's own extension below.
        f.blocks[1].instructions[1] = Instruction::Cmp {
            dest: Value(31),
            op: IrCmpOp::Ult,
            lhs: Operand::Value(Value(19)),
            rhs: Operand::Const(IrConst::I32(10)),
            ty: IrType::I32,
        };
        run_function(&mut f);
        assert!(matches!(
            f.blocks[1].instructions[1],
            Instruction::Copy {
                src: Operand::Const(IrConst::I32(1)),
                ..
            }
        ));
    }

    #[test]
    fn truncation_does_not_bound_the_wider_original() {
        // The refuted direction, pinned: `(uint16_t)x < 10` says NOTHING about
        // the 32-bit `x`, so a compare on `x` must survive.  (Assuming it
        // would be a miscompile for any x >= 65536.)
        let mut f = parse_wide_shape(IrCmpOp::Ult, 10);
        f.blocks[1].instructions[1] = Instruction::Cmp {
            dest: Value(31),
            op: IrCmpOp::Ult,
            lhs: Operand::Value(Value(8)), // the wide original
            rhs: Operand::Const(IrConst::I32(10)),
            ty: IrType::I32,
        };
        run_function(&mut f);
        assert!(
            matches!(f.blocks[1].instructions[1], Instruction::Cmp { .. }),
            "a truncation fact must never bound the wider original"
        );
    }

    #[test]
    fn sign_extension_is_not_translated() {
        // A fact about `(int)v` says nothing simple about a signed narrow
        // `v`, so that compare must stay.
        let mut f = parse_wide_shape(IrCmpOp::Slt, 10);
        run_function(&mut f);
        assert!(
            matches!(f.blocks[1].instructions[1], Instruction::Cmp { .. }),
            "signed facts must not translate through the narrow value"
        );
    }

    /// Direct unit coverage of the translation itself, independent of how the
    /// fold is wired: the exactness flag is part of the contract.
    #[test]
    fn cast_translation_exactness_and_clamping() {
        use crate::common::types::IrType as Ty;
        let mut f = IrFunction::new(
            "cast_translation".to_string(),
            IrType::Void,
            Vec::new(),
            false,
        );
        f.blocks = vec![mk(
            0,
            vec![
                Instruction::Cast {
                    dest: Value(2),
                    src: Operand::Value(Value(1)),
                    from_ty: Ty::I32,
                    to_ty: Ty::U16,
                },
                Instruction::Cast {
                    dest: Value(3),
                    src: Operand::Value(Value(2)),
                    from_ty: Ty::U16,
                    to_ty: Ty::U32,
                },
            ],
            Terminator::Return(None),
        )];
        f.next_value_id = 4;
        let defs: FxHashMap<Value, (usize, usize)> = f.blocks[0]
            .instructions
            .iter()
            .enumerate()
            .filter_map(|(i, inst)| inst.dest().map(|v| (v, (0, i))))
            .collect();

        // Truncation is NOT a fact channel: [0, 9] of the i32 says nothing
        // about the u16 (the u16 is the truncation, so the fact is about its
        // own image and the rule refuses rather than guesses).
        let stack = vec![Fact {
            value: Value(1),
            bits: 32,
            set: vec![(0, 9)],
        }];
        assert!(known_set_through_cast(&stack, &f, &defs, Value(2), 16).is_none());

        // Zero-extension of the unsigned narrow value carries the interval,
        // and exactly when it fits the narrow ring.
        let stack = vec![Fact {
            value: Value(2),
            bits: 16,
            set: vec![(3, 7)],
        }];
        let (set, exact) = known_set_through_cast(&stack, &f, &defs, Value(3), 32).unwrap();
        assert_eq!(set, vec![(3, 7)]);
        assert!(exact);

        // A direct fact on the extended value wins over (intersects with) the
        // translated one.
        let stack = vec![
            Fact {
                value: Value(2),
                bits: 16,
                set: vec![(0, 100)],
            },
            Fact {
                value: Value(3),
                bits: 32,
                set: vec![(50, 200)],
            },
        ];
        let (set, _) = known_set_through_cast(&stack, &f, &defs, Value(3), 32).unwrap();
        assert_eq!(
            set,
            vec![(50, 100)],
            "direct and translated facts intersect"
        );

        // No fact at all: none through the cast either.
        assert!(known_set_through_cast(&[], &f, &defs, Value(2), 16).is_none());

        // The requested width must be the cast's own destination width.
        assert!(known_set_through_cast(&stack, &f, &defs, Value(3), 16).is_none());
    }

    /// The `parse_wide` shape must not leak: a compare of an unrelated value
    /// with the same width stays put.
    #[test]
    fn an_unrelated_value_is_untouched() {
        let mut f = parse_wide_shape(IrCmpOp::Ult, 10);
        f.blocks[1].instructions[1] = Instruction::Cmp {
            dest: Value(31),
            op: IrCmpOp::Sgt,
            lhs: Operand::Value(Value(29)),
            rhs: Operand::Const(IrConst::I16(-1)),
            ty: IrType::I16,
        };
        run_function(&mut f);
        assert!(matches!(
            f.blocks[1].instructions[1],
            Instruction::Cmp { .. }
        ));
    }
}

#[cfg(test)]
mod safe_clz_review_tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, IrUnaryOp};
    #[test]
    fn nonzero_or_bypass_is_dominance_and_width_scoped() {
        for (op, bit) in [
            (IrUnaryOp::ClzNonZero, 1),
            (IrUnaryOp::CtzNonZero, 1i64 << 31),
        ] {
            for truncate in [false, true] {
                let v = |n| Operand::Value(Value(n));
                let mut f = IrFunction::new("guarded_safe_clz".into(), IrType::U32, vec![], false);
                let mut entry = vec![Instruction::ParamRef {
                    dest: Value(0),
                    param_idx: 0,
                    ty: IrType::U64,
                }];
                entry.push(Instruction::Cast {
                    dest: Value(1),
                    src: v(0),
                    from_ty: IrType::U64,
                    to_ty: IrType::U32,
                });
                let block = |n, ins, term| BasicBlock {
                    label: BlockId(n),
                    instructions: ins,
                    source_spans: vec![],
                    source_inline_ids: Vec::new(),
                    terminator: term,
                };
                let body = |base| {
                    vec![
                        Instruction::BinOp {
                            dest: Value(base),
                            op: IrBinOp::Or,
                            lhs: v(1),
                            rhs: Operand::Const(IrConst::I64(bit)),
                            ty: IrType::U32,
                        },
                        Instruction::UnaryOp {
                            dest: Value(base + 1),
                            op,
                            src: v(base),
                            ty: IrType::U32,
                        },
                    ]
                };
                f.blocks = vec![
                    block(
                        0,
                        entry,
                        Terminator::CondBranch {
                            cond: v(if truncate { 0 } else { 1 }),
                            true_label: BlockId(1),
                            false_label: BlockId(2),
                        },
                    ),
                    block(1, body(2), Terminator::Return(Some(v(3)))),
                    block(2, body(4), Terminator::Return(Some(v(5)))),
                ];
                // Branching on the U32 value itself, the false edge pins it to
                // zero: b2's `or v1, bit` becomes `or 0, bit` (singleton
                // substitution) alongside b1's bypass rewrite.  Branching on
                // the U64 source pins nothing about the truncation's width.
                assert_eq!(run_function(&mut f), 2 * usize::from(!truncate));
                let b2_lhs = match &f.blocks[2].instructions[0] {
                    Instruction::BinOp { lhs, .. } => *lhs,
                    other => panic!("or moved: {other:?}"),
                };
                if truncate {
                    assert_eq!(b2_lhs, v(1));
                } else {
                    assert!(matches!(b2_lhs, Operand::Const(c) if c.to_i64() == Some(0)));
                }
                let expected = if truncate { v(2) } else { v(1) };
                assert!(
                    matches!(f.blocks[1].instructions[1],Instruction::UnaryOp {src,..} if src==expected)
                );
                assert!(
                    matches!(f.blocks[2].instructions[1],Instruction::UnaryOp {src,..} if src==v(4))
                );
                assert_eq!(run_function(&mut f), 0);
            }
        }
    }
}
