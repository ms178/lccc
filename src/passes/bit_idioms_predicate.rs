//! Predicate materialization: `c ? 1 : 0` and `c ? 0 : 1` are the comparison
//! that the select is hiding.
//!
//! C source spells a boolean result in two different ways.  `return a != b;`
//! lowers to the comparison itself, whose value is already the `0`/`1` carrier
//! and which every backend emits as one `setcc` off the flags.  The equivalent
//! `return a != b ? 1 : 0;` (LLVM and GCC canonicalize both to the same IR)
//! instead lowers to a `Select` over the two constants, and a `Select` needs
//! its own arms in registers: x86 materializes `mov $1,%ecx; mov $0,%eax;
//! cmovne` where the comparison alone would be `xor %eax,%eax; setne %al`.
//!
//! The rewrite is a pure substitution of ONE instruction, and it never needs a
//! new value:
//!
//! * `select(c, 1, 0)` is `(c != 0)` and `select(c, 0, 1)` is `(c == 0)`, so a
//!   condition that is already a comparison of the right type is copied
//!   (`1, 0`) or replaced by that comparison with the inverted predicate
//!   (`0, 1`, single-use condition only, so no second compare is emitted).
//! * Any other integer condition of the select's width gets the zero-test it
//!   was hiding: `Cmp { Ne | Eq, c, 0 }`.  The select's arm constants are
//!   already `0`/`1` *in the select's ring* (the frontend may emit them at a
//!   wider `IrConst` type than `ty`; see `const_in_ring`), so the comparison's
//!   `0`/`1` carrier is the same value the select produced.
//!
//! Why the arms must be `1, 0` and not merely "zero or one": `select(c, 1, 1)`
//! and `select(c, 0, 0)` are constant folds, not comparisons, and a `Select`
//! whose arms are equal is handled where it belongs (`simplify`).  Both arms
//! are checked against the select's ring width, so a `1` that only looks like
//! one after truncation is not accepted.
//!
//! The rewrite is deliberately not extended to non-boolean arm pairs
//! (`select(c, 5, 3)`), to float or vector selects, or to conditions of a
//! different width than the result: the first has no cheaper form, `setcc`
//! does not exist for the last two, and a narrower condition would have to be
//! widened first (that widening is `simplify`'s job and would need a value of
//! its own).

use super::*;

use crate::common::fx_hash::FxHashSet;

/// The comparison behind an operand, through `Copy` chains only.
///
/// An integer `Cast` is NOT transparent: a cast away from `0`/`1` keeps the
/// zero-ness but changes the carrier width, and the replacement below reuses
/// the comparison's own operands.
fn comparison(
    op: Operand,
    defs: &[Option<Instruction>],
) -> Option<(Value, IrCmpOp, Operand, Operand, IrType)> {
    let Operand::Value(v) = peel_copies(op, defs) else {
        return None;
    };
    match defs.get(v.0 as usize).and_then(Option::as_ref) {
        Some(Instruction::Cmp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        }) => Some((*dest, *op, *lhs, *rhs, *ty)),
        _ => None,
    }
}

/// Is this operand a `0`/`1` value, seen through `Copy`s and integer casts?
///
/// A comparison yields `0`/`1`, and materializing an integer of any width from
/// a `0`/`1` value keeps it `0`/`1` (widening cannot introduce a bit, and
/// truncating a value that has at most one low bit cannot drop one).  So the
/// chain ends at a `Cmp` from ANY integer width, unlike [`comparison`], which
/// answers only when the comparison itself is usable in place of the select.
fn boolean_operand(mut op: Operand, defs: &[Option<Instruction>]) -> bool {
    for _ in 0..32 {
        let Operand::Value(v) = op else { return false };
        match defs.get(v.0 as usize).and_then(Option::as_ref) {
            Some(Instruction::Cmp { .. }) => return true,
            Some(Instruction::Copy { src, .. }) => op = *src,
            Some(Instruction::Cast {
                src,
                from_ty,
                to_ty,
                ..
            }) if from_ty.is_integer() && to_ty.is_integer() => op = *src,
            _ => return false,
        }
    }
    false
}

/// The integer type a value is carried at.
///
/// Only producers whose type is part of the instruction shape are covered;
/// anything else (addresses, aggregate results, calls) fails closed.  The fold
/// uses this to prove the condition is exactly as wide as the select's result,
/// which is what makes a single-width `test` the whole computation.
fn integer_carrier(v: Value, defs: &[Option<Instruction>]) -> Option<IrType> {
    let ty = match defs.get(v.0 as usize).and_then(Option::as_ref)? {
        Instruction::ParamRef { ty, .. }
        | Instruction::Load { ty, .. }
        | Instruction::Cmp { ty, .. }
        | Instruction::BinOp { ty, .. }
        | Instruction::UnaryOp { ty, .. }
        | Instruction::Select { ty, .. }
        | Instruction::Cast { to_ty: ty, .. } => *ty,
        _ => return None,
    };
    ty.is_integer().then_some(ty)
}

/// `select(c, 1, 0)` -> `c != 0`, `select(c, 0, 1)` -> `c == 0`.
///
/// `use_counts` guards the one rewrite that would otherwise clone a
/// comparison: replacing `select(c, 0, 1)` by the INVERTED comparison is only
/// a saving while the original comparison has no other reader.
pub(crate) fn fold_predicate_select(
    inst: &Instruction,
    defs: &[Option<Instruction>],
    use_counts: &[u32],
) -> Option<Instruction> {
    let Instruction::Select {
        dest,
        cond,
        true_val,
        false_val,
        ty,
    } = inst
    else {
        return None;
    };
    if !ty.is_integer() {
        return None;
    }
    let bits = ty.size() * 8;
    // Which arm is the `1`, if this is a boolean materialization at all.
    let positive = match (
        const_in_ring(*true_val, bits),
        const_in_ring(*false_val, bits),
    ) {
        (Some(1), Some(0)) => true,
        (Some(0), Some(1)) => false,
        _ => return None,
    };
    // The condition may already BE the `0`/`1` value the select re-creates.
    // `comparison` follows copies only, so a hit means the comparison's own
    // operands can stand in for it -- which is what makes the rewrites below
    // free of extra instructions.
    let boolean = boolean_operand(*cond, defs);
    let carrier = match peel_copies(*cond, defs) {
        Operand::Value(v) => integer_carrier(v, defs),
        Operand::Const(_) => None,
    };
    let comparison = comparison(*cond, defs);
    // The select's carrier and the comparison's may differ in signedness
    // alone (`u32 <= u32 ? 1 : 0` returns an `int`); every rewrite here is
    // about the `0`/`1` VALUE, which is bit-identical at the same width, so
    // the select's own type wins and the operands keep theirs.
    let same_size =
        comparison.is_some_and(|c| c.4.is_integer() && ty.is_integer() && c.4.size() == ty.size());
    if let (true, Some(carrier)) = (positive, carrier)
        && boolean
    {
        // Already the boolean -- only the carrier has to be restated.
        return Some(if carrier == *ty {
            Instruction::Copy {
                dest: *dest,
                src: *cond,
            }
        } else {
            Instruction::Cast {
                dest: *dest,
                src: *cond,
                from_ty: carrier,
                to_ty: *ty,
            }
        });
    }
    if let (false, true, Some((cmp_dest, cmp_op, cmp_lhs, cmp_rhs, cmp_ty))) =
        (positive, same_size, comparison)
        && use_counts.get(cmp_dest.0 as usize).copied() == Some(1)
    {
        // `c ? 0 : 1` is `!c`, and the only reader of the comparison is this
        // select, so the inverted predicate replaces both.  A `Cmp`'s type is
        // its OPERANDS' type -- the backends extend the operands by it -- so
        // it stays the comparison's: restating it as the select's carrier
        // turned `x < 0 ? 0u : 1u` into `Sge x, 0` at U32, which RISC-V
        // lowered as a zero-extension followed by a signed compare, so every
        // negative x answered 1 (-O2).  The `0`/`1` result is the same value
        // in either carrier.
        return Some(Instruction::Cmp {
            dest: *dest,
            op: cmp_op.inverse(),
            lhs: cmp_lhs,
            rhs: cmp_rhs,
            ty: cmp_ty,
        });
    }
    if boolean {
        // A `0`/`1` condition that the rewrites above could not take (a shared
        // comparison in the negative polarity) keeps the select: testing a
        // value that is already a boolean costs a `setcc` on top of the
        // `setcc` that made it.
        return None;
    }
    // Materialize the zero-test the select was hiding.  The condition may be
    // narrower than the result only if it would have to be widened first,
    // which is not free and is not this fold's job.
    let peeled = peel_copies(*cond, defs);
    let Operand::Value(cond_value) = peeled else {
        return None;
    };
    let cond_ty = integer_carrier(cond_value, defs)?;
    if cond_ty.size() != ty.size() {
        return None;
    }
    // The zero test compares the condition, so it is typed by the condition.
    Some(Instruction::Cmp {
        dest: *dest,
        op: if positive { IrCmpOp::Ne } else { IrCmpOp::Eq },
        lhs: *cond,
        rhs: Operand::Const(IrConst::from_i64(0, cond_ty)),
        ty: cond_ty,
    })
}

/// A comparison against zero, as `(comparison value, predicate, tested value)`.
///
/// `Eq`/`Ne` only: the merge below turns a *zero test of a disjunction* into a
/// boolean combine, and an ordering predicate has no such law.
///
/// Returns the comparison's destination, its predicate, the tested value and
/// the comparison's own operand type.  The operand type is reported separately
/// from `ty` (the disjunction's carrier type) because the two may differ in
/// signedness alone: a `u32` operand compared against `0` produces its `0`/`1`
/// carrier at `U32`, while the `or` that combines two such carriers may be
/// typed at the function's `int` return (`I32`).  The `0`/`1` value is
/// bit-identical at the same width, so the merge is sound whenever the two
/// tested values share one operand type; the carrier mismatch is repaired by
/// the caller with a (value-preserving) cast of the merged comparison.
fn zero_test(
    op: Operand,
    defs: &[Option<Instruction>],
) -> Option<(Value, IrCmpOp, Operand, IrType)> {
    let Operand::Value(v) = peel_copies(op, defs) else {
        return None;
    };
    let Some(Instruction::Cmp {
        dest,
        op: cmp_op @ (IrCmpOp::Eq | IrCmpOp::Ne),
        lhs,
        rhs,
        ty: cmp_ty,
    }) = defs.get(v.0 as usize).and_then(Option::as_ref)
    else {
        return None;
    };
    // The tested value's width must be an integer type; it need not equal the
    // carrier `ty` -- only the (width-independent) zero-ness of the `0`/`1`
    // result couples them, and the caller casts that result to `ty`.
    if !cmp_ty.is_integer() {
        return None;
    }
    let bits = cmp_ty.size() * 8;
    let value = if const_in_ring(*rhs, bits) == Some(0) {
        *lhs
    } else if const_in_ring(*lhs, bits) == Some(0) {
        *rhs
    } else {
        return None;
    };
    // A constant operand folds in `simplify`; here it would only move the
    // same constant into a new disjunction.
    matches!(value, Operand::Value(_)).then_some((*dest, *cmp_op, value, *cmp_ty))
}

/// `(a != 0) | (b != 0)` -> `(a | b) != 0`
/// and `(a == 0) & (b == 0)` -> `(a | b) == 0`.
///
/// Both are the same fact about bitwise disjunction: a disjunction is zero
/// exactly when both inputs are zero.  The `Ne`/`Or` form is its contrapositive
/// and the `Eq`/`And` form is its De Morgan dual; the two MIXED forms are not
/// rewrites at all (`(a == 0) | (b == 0)` is about two *separate* zeros), and
/// neither is `(a != 0) & (b != 0)` — that one is false for every pair that
/// shares no set bit, so it is refused rather than approximated.
///
/// The answer is a spliced pair: a fresh disjunction and the comparison that
/// keeps `dest`.  Both comparisons must have exactly one reader (this merge),
/// otherwise the selector would stay live and the splice would ADD an
/// instruction instead of removing two.
pub(crate) fn fold_predicate_merge(
    inst: &Instruction,
    defs: &[Option<Instruction>],
    use_counts: &[u32],
    fresh: Value,
    fresh2: Value,
) -> Option<(Vec<Instruction>, Instruction)> {
    let Instruction::BinOp {
        dest,
        op,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !ty.is_integer() {
        return None;
    }
    let (left, right) = (zero_test(*lhs, defs)?, zero_test(*rhs, defs)?);
    // Both zero tests must test values of the SAME operand type: the merged
    // disjunction `a | b` is a single `BinOp` and needs one operand type.  The
    // carrier `ty` may still differ in signedness alone -- the merged
    // comparison's `0`/`1` output is cast to it below -- but the operand width
    // must match the carrier width.  A width mismatch is refused on purpose:
    // the merged `a | b` is computed at the operand width, and re-tagging its
    // `0`/`1` result to a different-width carrier is only obviously value-
    // preserving when the two widths agree (the real-world shape is an
    // `unsigned` operand compared at `U32` whose boolean carrier is the
    // `int` return at `I32`: same width, signedness alone).
    if left.3 != right.3 {
        return None;
    }
    let op_ty = left.3;
    if op_ty.size() != ty.size() {
        return None;
    }
    let result_op = match (op, left.1, right.1) {
        (IrBinOp::Or, IrCmpOp::Ne, IrCmpOp::Ne) => IrCmpOp::Ne,
        (IrBinOp::And, IrCmpOp::Eq, IrCmpOp::Eq) => IrCmpOp::Eq,
        _ => return None,
    };
    for comparison in [left.0, right.0] {
        if use_counts.get(comparison.0 as usize).copied() != Some(1) {
            return None;
        }
    }
    let merged = Instruction::BinOp {
        dest: fresh,
        op: IrBinOp::Or,
        lhs: left.2,
        rhs: right.2,
        ty: op_ty,
    };
    let compare = Instruction::Cmp {
        dest: if op_ty == *ty { *dest } else { fresh2 },
        op: result_op,
        lhs: Operand::Value(fresh),
        rhs: Operand::Const(IrConst::from_i64(0, op_ty)),
        ty: op_ty,
    };
    if op_ty == *ty {
        // Carrier already matches: the comparison writes the result in place.
        Some((vec![merged], compare))
    } else {
        // The merged comparison yields `0`/`1` at the operand type; restate the
        // result at the disjunction's own carrier.  A `0`/`1` value is
        // bit-identical at every integer width, so the cast never changes the
        // value (it only re-tags the carrier, which the backend absorbs for a
        // `setcc` result).
        let cast = Instruction::Cast {
            dest: *dest,
            src: Operand::Value(fresh2),
            from_ty: op_ty,
            to_ty: *ty,
        };
        Some((vec![merged, compare], cast))
    }
}

/// Reusable buffers for the disjunction/conjunction flattening walks.
///
/// The walks run for every candidate instruction of every basic block, so
/// every buffer they allocate is overhead in a hot pass. The pass owns one
/// scratch and reuses it: `FxHashSet::clear` keeps the table's capacity and
/// the leaf list is cleared, not dropped, so a steady-state walk allocates
/// nothing at all.
#[derive(Default)]
pub(crate) struct FlattenScratch {
    /// The explicit worklist of the walk in progress.
    pending: Vec<Value>,
    /// The values the walk in progress has already visited.
    visited: FxHashSet<u32>,
    /// The leaves the walk in progress collected, as `(result, low, high)`.
    leaves: Vec<(Value, u64, u64)>,
    /// The constants of those leaves, as the lattice tests need them.
    constants: Vec<u64>,
}

/// The shape one disjunction/conjunction flattening accepts.
///
/// One walk serves every fold in this module; the specification says which
/// connective builds the tree, which operator every leaf comparison must use,
/// whether unsigned range leaves are accepted, and whether signed comparison
/// types are accepted.
#[derive(Clone, Copy)]
pub(crate) struct FlattenSpec {
    /// The connective of the tree being walked.
    tree: IrBinOp,
    /// The operator every leaf comparison must use.
    leaf_cmp: IrCmpOp,
    /// Whether an unsigned `x <= span` leaf (an interval) is accepted.
    ranges: bool,
    /// Whether signed comparison types are accepted.
    signed: bool,
    /// Whether a mask test may be expanded back into the constants it
    /// stands for.
    ///
    /// The subset-lattice fold emits a mask test, and a mask test *is* a
    /// lattice: `(x & ~M) == 0` holds exactly for the subsets of `M`. A
    /// later, wider disjunction must therefore be able to read such a leaf
    /// back as the set of constants it stands for, or a greedy inner fold
    /// would hide a larger lattice behind it. The range merge does not
    /// need this: its own output is already an interval, which the walk
    /// reads back directly.
    pub(crate) masks: bool,
}

impl FlattenSpec {
    /// The consecutive-equality range merge: `Eq` and unsigned `Ule` leaves
    /// over an unsigned operand, because its rewrite is the unsigned range
    /// test `(unsigned)(x - low) <= span`.
    const RANGE: FlattenSpec = FlattenSpec {
        tree: IrBinOp::Or,
        leaf_cmp: IrCmpOp::Eq,
        ranges: true,
        signed: false,
        masks: false,
    };

    /// The subset-lattice mask fold over an equality disjunction.
    ///
    /// Interval leaves are accepted: the range merge's own output is one,
    /// and a wider disjunction has to be able to read it back. The mask
    /// fold expands an interval into the points it stands for.
    pub(crate) const EQ_OR: FlattenSpec = FlattenSpec {
        tree: IrBinOp::Or,
        leaf_cmp: IrCmpOp::Eq,
        ranges: true,
        signed: true,
        masks: true,
    };

    /// The subset-lattice mask fold over an inequality conjunction.
    ///
    /// `masks: true` lets a child that an earlier fold already turned into a
    /// mask test be read back into the parent's lattice -- without it a
    /// greedy inner fold hides the larger lattice, and
    /// `(x != 0) & (x != 4) & (x != 8) & (x != 12)` stops after the first
    /// pair (`testl $-5` plus three more compares instead of one
    /// `andl $-13`).
    ///
    /// The READ-BACK is where the polarity matters, not the flag: see
    /// `flatten_tree`. An `Eq` mask test denotes the point set it accepts; a
    /// `Ne` mask test denotes that set's COMPLEMENT, and expanding it as the
    /// set itself is the inversion that made `(x != 4) & ((x & 1) != 0)`
    /// compile to `x & 1`. `flatten_tree` therefore expands only the `Eq`
    /// spelling, and a `Ne` mask test that reaches the walk is left as the
    /// point leaf it is. Both polarities keep the flag: it states "this spec
    /// may consume a mask-shaped child", which is true for both.
    pub(crate) const NE_AND: FlattenSpec = FlattenSpec {
        tree: IrBinOp::And,
        leaf_cmp: IrCmpOp::Ne,
        ranges: false,
        signed: true,
        masks: true,
    };

    /// Whether a leaf comparison of this type may be a leaf of this walk.
    ///
    /// The unsigned set is the range merge's: its rewrite is an unsigned
    /// range test, so the operand must be unsigned. The mask fold accepts
    /// signed operands too, because its rewrite is a bitwise zero test and a
    /// bitwise test reads the same bits whichever way they are signed.
    fn accepts_type(self, ty: IrType) -> bool {
        if self.signed {
            matches!(
                ty,
                IrType::U8
                    | IrType::U16
                    | IrType::U32
                    | IrType::U64
                    | IrType::I8
                    | IrType::I16
                    | IrType::I32
                    | IrType::I64
            )
        } else {
            matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64)
        }
    }
}

/// Expand a mask test into the point leaf it stands for.
///
/// The lattice budget for a leaf's point set: a leaf may stand for at most
/// this many points of the value it is keyed on, and the whole tree may not
/// exceed `MAX_OR_TREE_NODES` points. Enumerating past it is what the
/// destination reading below exists to avoid.
const MAX_LATTICE_POINTS: u64 = MAX_OR_TREE_NODES as u64;

/// A leaf of the form `(y & C) == k`, where `y` is itself an `And` of some
/// value `x` with `C`, denotes exactly ONE point of `y`:
///
///     y = x & C  =>  y & ~C == 0  =>  (y & C) == k  <=>  y == k
///
/// The last step is the whole story, and it is why the expansion needs no
/// enumeration at all: `y` has no bits outside `C`, so masking it by `C`
/// cannot pin anything the comparison did not already pin. The dual leaf
/// `(y & C) != k` is the same argument with the sense inverted -- it rejects
/// the single point `k` of `y`.
///
/// The leaf is therefore appended as the single point `k`, and the operand
/// returned is the AND's DESTINATION (`y`), not the value the AND reads.
/// Returning `x` and enumerating `k | subsets(~C)` would be equally correct
/// arithmetic but would describe 2^popcount(~C) points of `x`, which exceeds
/// any enumeration budget for an ordinary byte-mask test; keying on `y` makes
/// every mask test a one-point leaf.
///
/// `k`'s bits outside `C` must be clear, or the leaf accepts nothing and
/// there is no point to stand for (the pinned bits are not among the kept
/// ones).
pub(crate) enum MaskLeaf {
    /// The leaf is a mask test over the And's destination; its single point
    /// has already been pushed to `leaves`.
    Expanded(Value),
    /// There is no `And` to read, or the comparison pins bits the `And`
    /// drops: this is not a mask test.
    NotAMask,
}

pub(crate) fn expand_mask_test(
    leaf_result: Value,
    and_dest: Value,
    k: u64,
    ty: IrType,
    defs: &[Option<Instruction>],
    leaves: &mut Vec<(Value, u64, u64)>,
) -> MaskLeaf {
    let bits = ty.size() * 8;
    if !(1..=64).contains(&bits) {
        return MaskLeaf::NotAMask;
    }
    let ring = u64::MAX >> (64 - bits);
    let Some(Instruction::BinOp {
        dest,
        op: IrBinOp::And,
        lhs: Operand::Value(and_input),
        rhs: Operand::Const(keep_const),
        ty: and_ty,
    }) = defs.get(and_dest.0 as usize).and_then(Option::as_ref)
    else {
        return MaskLeaf::NotAMask;
    };
    if *dest != and_dest || *and_ty != ty {
        return MaskLeaf::NotAMask;
    }
    // The AND keeps the bits inside the mask; the bits outside it are the
    // ones the comparison pins.
    let Some(keep) = const_in_ring(Operand::Const(*keep_const), bits) else {
        return MaskLeaf::NotAMask;
    };
    let mask = ring ^ keep;
    // The pinned bits must be among the kept ones. Otherwise the leaf
    // accepts nothing, and there is no point to stand for.
    if k & mask != 0 {
        return MaskLeaf::NotAMask;
    }
    // Two exact readings, and the choice is what the caller can USE.
    //
    // Over the And's DESTINATION `y = x & keep`, the leaf is one point: `y` has
    // no bits outside `keep`, so `y & keep == k` is `y == k` and `y & keep != k`
    // is `y != k`. That is the reading to take when the destination is the value
    // the surrounding tree is already talking about.
    //
    // Over the And's INPUT `x`, the leaf is the point SET `k | subsets(mask)`,
    // which is a lattice with base `k` and mask `mask`. That is the reading to
    // take when the tree keys on the input -- which is exactly the case for a
    // leaf this very fold emitted (`fold_eq_or_mask` writes `And(x, not_mask)`
    // and compares it, so a later, wider walk sees the And's input as the tree's
    // operand and must be able to count the leaf as the set it denotes).
    //
    // The caller tells us which by passing the operand it already has; the
    // And input is returned, and the single point `k` is what a *destination*
    // reading would want instead -- so both are supplied by the caller through
    // `common_operand` and the mismatch check refuses a genuinely mixed tree.
    //
    // `mask.count_ones() >= 64` means `mask == ring` and `keep == 0`: the And
    // clears everything, so the leaf is the single point 0 (or its complement).
    // The set is `k | subsets(mask)`, capped by the caller's lattice budget.
    // How many points the input reading would enumerate, and whether they all
    // fit the tree's budget. `mask == ring` squares to 2^width, so the shift is
    // checked rather than trusted.
    let points = 1u64.checked_shl(mask.count_ones()).unwrap_or(u64::MAX);
    let room = MAX_OR_TREE_NODES.saturating_sub(leaves.len());
    if points > MAX_LATTICE_POINTS || points > room as u64 {
        // Too wide to enumerate over the input -- but over the destination it
        // is still exactly one point, so offer that reading instead.
        leaves.push((leaf_result, k, k));
        return MaskLeaf::Expanded(and_dest);
    }
    let mut subset = 0u64;
    loop {
        let point = k.wrapping_add(subset) & ring;
        leaves.push((leaf_result, point, point));
        if subset == mask {
            break;
        }
        subset = subset.wrapping_sub(mask) & mask;
    }
    MaskLeaf::Expanded(*and_input)
}

/// Flatten one side of a disjunction/conjunction into leaves over one value.
///
/// Returns the tested operand `x` and the common comparison type. Every leaf
/// is appended to `scratch.leaves` as `(result, low, high)`: `low == high` for
/// a point leaf, `low < high` for an interval leaf. Besides point leaves, the
/// walk accepts unsigned `Ule` range predicates (including the
/// `(x - low) <= span` form this module emits) and same-width integer casts
/// of boolean leaves. That lets a later, wider OR continue folding after an
/// earlier child was rewritten during the scan or a simplification removed
/// its zero subtraction (for example, `(x == 0 || x == 1) || x == 2`).
///
/// A mask test is read back as the set of constants it stands for, so a
/// disjunction whose child was already folded into a mask test still sees
/// the whole lattice: `(x == 0) | (x == 4) | (x == 8) | (x == 12)` keeps
/// its four-element lattice even though the inner `(x == 0) | (x == 4)`
/// was folded into a mask test first.
///
/// Any other comparison, a non-comparison, a different tested operand, or a
/// signed/non-scalar range declines the whole side. The bounded iterative
/// walk avoids recursion on long source-level OR chains.
fn flatten_tree(
    op: Operand,
    defs: &[Option<Instruction>],
    spec: FlattenSpec,
    scratch: &mut FlattenScratch,
) -> Option<(Value, IrType)> {
    let Operand::Value(root) = op else {
        return None;
    };
    scratch.pending.clear();
    scratch.pending.push(root);
    scratch.visited.clear();
    let mut common_operand = None;

    while let Some(value) = scratch.pending.pop() {
        if scratch.visited.contains(&value.0) {
            continue;
        }
        if scratch.visited.len() >= MAX_OR_TREE_NODES {
            return None;
        }
        let inst = defs.get(value.0 as usize).and_then(Option::as_ref)?;
        scratch.visited.insert(value.0);
        match inst {
            Instruction::Cmp {
                dest,
                op,
                lhs: Operand::Value(x),
                rhs: Operand::Const(c),
                ty,
            } if *dest == value && *op == spec.leaf_cmp && spec.accepts_type(*ty) => {
                // Interpret the constant in the comparison's ring. In
                // particular, a U64 value with its high bit set is stored as a
                // negative I64 carrier but remains a valid U64 constant.
                let constant = const_in_ring(Operand::Const(*c), ty.size() * 8)?;
                // A mask test is a leaf over the And's DESTINATION, not over
                // the value the And reads, because that destination is the
                // only value for which the comparison names a single point:
                // `y & ~keep == 0` makes `y & keep == k` mean `y == k`
                // exactly, for every mask and every width.
                //
                // That distinction is not cosmetic. Keyed on the And's INPUT,
                // an ordinary byte-mask test stands for 2^popcount(~keep)
                // points of `x`, which no enumeration budget covers; and
                // narrowing such a leaf to the single constant the comparison
                // pins -- which is what the previous code did when the census
                // overflowed -- silently shrinks the set the leaf denotes.
                // That is the defect that made `(x != 4) & ((x & 1) != 0)`
                // compile to `x & 1`, wrong at 30 of the first 64 values.
                //
                // Both senses use the same one-point leaf: an `Eq` tree
                // accepts the point, a `Ne` tree rejects it, and the lattice
                // arithmetic below consumes "the points this leaf stands for"
                // either way.
                match if spec.masks {
                    expand_mask_test(*dest, *x, constant, *ty, defs, &mut scratch.leaves)
                } else {
                    MaskLeaf::NotAMask
                } {
                    MaskLeaf::Expanded(masked_x) => {
                        if let Some((old_x, old_ty)) = common_operand {
                            if old_x != masked_x || old_ty != *ty {
                                return None;
                            }
                        } else {
                            common_operand = Some((masked_x, *ty));
                        }
                    }
                    MaskLeaf::NotAMask => {
                        if let Some((old_x, old_ty)) = common_operand {
                            if old_x != *x || old_ty != *ty {
                                return None;
                            }
                        } else {
                            common_operand = Some((*x, *ty));
                        }
                        scratch.leaves.push((*dest, constant, constant));
                    }
                }
            }
            Instruction::Cmp {
                dest,
                op: IrCmpOp::Ule,
                lhs: Operand::Value(sub),
                rhs: Operand::Const(span),
                ty,
            } if spec.ranges
                && *dest == value
                && matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) =>
            {
                // Every unsigned `x <= span` is the interval [0, span].
                // When the LHS is a recognized `x - low`, recover its
                // original interval [low, low + span] as well. If the
                // subtraction's interval would wrap, keep the compare in its
                // actual value domain (`sub` itself) instead of pretending it
                // is one interval over the source `x`.
                let width = ty.size() * 8;
                let full = u64::MAX >> (64 - width);
                let span = const_in_ring(Operand::Const(*span), width)?;
                let direct = (*sub, 0);
                let parsed_sub = match defs.get(sub.0 as usize).and_then(Option::as_ref) {
                    Some(Instruction::BinOp {
                        dest: sub_dest,
                        op: IrBinOp::Sub,
                        lhs: Operand::Value(x),
                        rhs: Operand::Const(low),
                        ty: sub_ty,
                    }) if *sub_dest == *sub && sub_ty == ty => {
                        const_in_ring(Operand::Const(*low), width)
                            .filter(|&low| low.checked_add(span).is_some_and(|high| high <= full))
                            .map(|low| (*x, low))
                    }
                    _ => None,
                };
                let (x, low) = parsed_sub.unwrap_or(direct);
                let high = low.checked_add(span).filter(|&high| high <= full)?;
                if let Some((old_x, old_ty)) = common_operand {
                    if old_x != x || old_ty != *ty {
                        return None;
                    }
                } else {
                    common_operand = Some((x, *ty));
                }
                scratch.leaves.push((*dest, low, high));
            }
            Instruction::BinOp {
                dest,
                op,
                lhs: Operand::Value(lhs),
                rhs: Operand::Value(rhs),
                ty,
            } if *dest == value && *op == spec.tree && ty.is_integer() => {
                // The IR is in SSA form, so shared subtrees are harmless and
                // visited once. The explicit worklist avoids stack growth for
                // long source-level OR chains.
                scratch.pending.push(*rhs);
                scratch.pending.push(*lhs);
            }
            Instruction::Cast {
                dest,
                src: Operand::Value(src),
                from_ty,
                to_ty,
            } if *dest == value && from_ty.is_integer() && to_ty.is_integer() => {
                // Equality/range results are 0 or 1, so a cast of a boolean
                // carrier preserves the bit pattern at every integer width:
                // the value is 0 or 1 either way. A cast of another width is
                // followed as well, because the fold that emits one (a
                // comparison at the operand's width under a wider carrier)
                // must not hide the comparison from a wider disjunction.
                scratch.pending.push(*src);
            }
            _ => return None,
        }
    }

    common_operand
}

/// `(x == c) | (x == c+1) | ... | (x == c+k)` collapses to one range test.
///
/// A disjunction of equality tests against *consecutive* constants is true
/// exactly when `x` falls in the half-open unsigned interval
/// `[c, c+k]`, which is the single comparison `(unsigned)(x - c) <= k`. The
/// subtraction wraps for `x < c`, producing a value far above `k`, so the
/// unsigned comparison is false there -- the wrap is the guard, not a
/// hazard, which is why the rewrite is restricted to unsigned carriers (a
/// signed `x - c` would be a signed overflow, undefined in C, when `x < c`).
///
/// The disjunction's point/range leaves are collected across any association,
/// sorted, and merged when they overlap or touch. This also lets a parent OR
/// absorb a child range that an earlier scan step already generated. The fold
/// accepts one merged range and, optionally, one disjoint singleton whose
/// existing comparison is reused in place; any more complex union declines.
/// It does not re-emit an already formed range plus a disjoint singleton: a
/// merge must occur in this invocation, so a second optimization iteration
/// cannot keep rebuilding the same expression.
///
/// `use_counts` is accepted for symmetry with [`fold_predicate_merge`] but is
/// not required: the rewrite is a pure substitution of the disjunction, so a
/// leaf that keeps other readers simply stays defined and is left alone.
pub(crate) fn fold_consecutive_eq_or(
    inst: &Instruction,
    defs: &[Option<Instruction>],
    _use_counts: &[u32],
    fresh: Value,
    fresh2: Value,
    fresh3: Value,
    scratch: &mut FlattenScratch,
) -> Option<(Vec<Instruction>, Instruction)> {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::Or,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !ty.is_integer() {
        return None;
    }
    // Flatten both sides; they must test the same operand at the same type.
    scratch.leaves.clear();
    let (x, cty) = {
        let (x1, cty1) = flatten_tree(*lhs, defs, FlattenSpec::RANGE, scratch)?;
        let (x2, cty2) = flatten_tree(*rhs, defs, FlattenSpec::RANGE, scratch)?;
        if x1 != x2 || cty1 != cty2 {
            return None;
        }
        (x1, cty1)
    };
    // The range test is unsigned; the carrier must match the operand width so
    // the `0`/`1` results are bit-identical where they meet.
    if !matches!(cty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) {
        return None;
    }
    if cty.size() != ty.size() {
        return None;
    }
    if scratch.leaves.len() < 2 {
        return None;
    }

    // Sort and deduplicate identical intervals. Adjacent or overlapping
    // intervals form one maximal run; remember that at least one merge took
    // place so a pre-existing range OR an unrelated singleton is not
    // needlessly reconstructed on every pass iteration.
    scratch.leaves.sort_by_key(|leaf| (leaf.1, leaf.2));
    scratch.leaves.dedup_by_key(|leaf| (leaf.1, leaf.2));
    if scratch.leaves.len() < 2 {
        return None;
    }
    let mut runs: Vec<(u64, u64, Value)> = Vec::new();
    let mut merged_any = false;
    for &(leaf, low, high) in &scratch.leaves {
        if let Some(last) = runs.last_mut()
            && (low <= last.1 || last.1.checked_add(1) == Some(low))
        {
            last.1 = last.1.max(high);
            merged_any = true;
        } else {
            runs.push((low, high, leaf));
        }
    }
    if !merged_any {
        return None;
    }

    let mut range = None;
    let mut singletons = Vec::new();
    for &(low, high, leaf) in &runs {
        if low < high {
            if range.replace((low, high)).is_some() {
                return None;
            }
        } else {
            singletons.push(leaf);
        }
    }
    let (cmin, cmax) = range?;
    if singletons.len() > 1 {
        return None;
    }
    let span = cmax - cmin; // >= 1

    let sub = Instruction::BinOp {
        dest: fresh,
        op: IrBinOp::Sub,
        lhs: Operand::Value(x),
        rhs: Operand::Const(IrConst::from_i64(cmin as i64, cty)),
        ty: cty,
    };
    // A mixed-run result needs the range boolean as an input to the final
    // `Or`, even when the carrier already matches; reserve `fresh2` for it.
    // Only a lone range can write its comparison directly to the old dest.
    let range_cmp_dest = if singletons.is_empty() && cty == *ty {
        *dest
    } else {
        fresh2
    };
    let range_cmp = Instruction::Cmp {
        dest: range_cmp_dest,
        op: IrCmpOp::Ule,
        lhs: Operand::Value(fresh),
        rhs: Operand::Const(IrConst::from_i64(span as i64, cty)),
        ty: cty,
    };

    match singletons.as_slice() {
        // One run, no singleton: the range comparison is the whole result.
        [] => {
            if cty == *ty {
                Some((vec![sub], range_cmp))
            } else {
                // Re-tag the `0`/`1` range result at the disjunction's carrier.
                let cast = Instruction::Cast {
                    dest: *dest,
                    src: Operand::Value(fresh2),
                    from_ty: cty,
                    to_ty: *ty,
                };
                Some((vec![sub, range_cmp], cast))
            }
        }
        // One range run and one singleton: reuse the singleton's comparison
        // and disjoin it with the range result at the original carrier.
        //
        // The range result and the reused singleton comparison are both `0`/`1`
        // values at the range's own (unsigned) type, so a carrier of another
        // signedness is reached by disjoining at the comparison's type and
        // re-tagging the `0`/`1` result -- the same value-preserving cast the
        // range-only arm applies. Declining the fold instead would drop a
        // rewrite that is exact.
        [sing] => {
            let sing_dest = *sing;
            if cty == *ty {
                let or = Instruction::BinOp {
                    dest: *dest,
                    op: IrBinOp::Or,
                    lhs: Operand::Value(fresh2),
                    rhs: Operand::Value(sing_dest),
                    ty: *ty,
                };
                Some((vec![sub, range_cmp], or))
            } else {
                // Disjoin at the comparison's own type, then re-tag the `0`/`1`
                // result at the carrier.
                let or = Instruction::BinOp {
                    dest: fresh3,
                    op: IrBinOp::Or,
                    lhs: Operand::Value(fresh2),
                    rhs: Operand::Value(sing_dest),
                    ty: cty,
                };
                let cast = Instruction::Cast {
                    dest: *dest,
                    src: Operand::Value(fresh3),
                    from_ty: cty,
                    to_ty: *ty,
                };
                Some((vec![sub, range_cmp, or], cast))
            }
        }
        // The guard above caps singletons at one; anything else declines.
        _ => None,
    }
}

/// Does the sorted, deduplicated set of constants form the COMPLETE subset
/// lattice of some bit-mask `M`?
///
/// A complete subset lattice of `M` is the set of all values `s` with
/// `s & ~M == 0` — every subset of the bits set in `M`. There are exactly
/// `2^popcount(M)` such values. When a disjunction of equality tests
/// covers ALL of them, the test "x is one of these constants" is
/// equivalent to "every set bit of x lies within M", i.e. `(x & ~M) == 0`.
///
/// The check is: (1) `M` is the bitwise union of all constants, (2) every
/// constant is a subset of `M`, and (3) the count equals `2^popcount(M)`.
/// If all three hold, the constants are distinct subsets of `M` and there
/// are exactly as many as the lattice has, so they ARE the lattice.
///
/// Returns `Some(M)` when the lattice is complete, `None` otherwise.
fn subset_lattice_mask(constants: &[u64]) -> Option<u64> {
    if constants.is_empty() {
        return None;
    }
    let m: u64 = constants.iter().fold(0u64, |acc, &c| acc | c);
    let popcount = m.count_ones() as usize;
    // `2^popcount` must fit in the constant count; reject overflow.
    let lattice_size = 1u64.checked_shl(popcount as u32)?;
    if constants.len() as u64 != lattice_size {
        return None;
    }
    for &c in constants {
        // Every constant must be a subset of M: no bit outside M.
        if c & !m != 0 {
            return None;
        }
    }
    Some(m)
}

/// `(x == c0) | (x == c1) | ... | (x == cn)` where the constants form a
/// complete subset lattice of a bit-mask collapses to one mask test.
///
/// This is the multi-point generalization of the consecutive-equality range
/// merge. The range merge handles constants that are consecutive integers
/// (an arithmetic progression); this fold handles constants that are all
/// subsets of a bit-mask (a combinatorial lattice). Both are the same fact
/// about a disjunction of equality tests: the disjunction is true exactly
/// when x belongs to the set, and when that set has a compact bit-level
/// description, a single AND + comparison replaces the disjunction.
///
/// GCC 16.2 and Clang 23.1.7 both recognise this pattern:
/// `(x == 0) | (x == 4) | (x == 8) | (x == 12)` emits
/// `andl $-13, %edi; sete %al` (GCC) / `testl $-13, %edi; sete %al` (Clang)
/// — 4 instructions against the 12 the naive disjunction costs.
///
/// The rewrite is restricted to integer carriers of at most 64 bits (same
/// guard as the range merge: the `~M` constant and the `0`/`1` result are
/// bit-identical at the operand width). Signed carriers are accepted, and
/// that is the point: the rewrite is a bitwise test, and a bitwise test
/// reads the same bits whichever way they are signed. GCC 16.2 and Clang
/// 23.1.7 emit the very same `and`/`test` for a signed `int` operand as for
/// an `unsigned` one, and so does this fold. A carrier whose signedness
/// differs from the comparison's is handled by re-tagging the `0`/`1` result
/// through a value-preserving cast.
///
/// A lattice need not contain zero. It is then `base + s` for the subsets
/// `s` of a mask, and the test has two exact spellings:
///
/// * `base & M == 0` — the base's bits are outside the mask, so the set is
///   `base | subsets(M)` and `(x & ~M) == base` tests membership with one
///   AND and one comparison. There is no subtraction, so no overflow, and
///   the form is valid for a signed carrier too. GCC 16.2 and Clang 23.1.7
///   both emit `andl $-3, %edi; cmpl $1, %edi; sete %al` for
///   `(x == 1) | (x == 3)`.
/// * otherwise — the set is `base + subsets(M)` and the test is
///   `(x - base) & ~M == 0`, one subtraction more. `x - base` wraps for
///   `x < base`, which is defined for an unsigned carrier and undefined
///   for a signed one, so this form is unsigned-only. GCC 16.2 emits
///   `subl $3, %edi; andl $-3, %edi; sete %al` for
///   `(x == 3) | (x == 5)`, and `subl $5, %edi; andl $-6, %edi; sete %al`
///   for `(x == 5) | (x == 6) | (x == 9) | (x == 10)`.
///
/// Also handles the De Morgan dual: `(x != c0) & (x != c1) & ...` where the
/// constants form a complete subset lattice of mask `M` collapses to
/// `(x & ~M) != 0`. GCC 16.2 and Clang 23.1.7 both emit
/// `andl $-13, %edi; setne %al` / `testl $-13, %edi; setne %al` for
/// `(x!=0)&(x!=4)&(x!=8)&(x!=12)`.
pub(crate) fn fold_eq_or_mask(
    inst: &Instruction,
    defs: &[Option<Instruction>],
    _use_counts: &[u32],
    fresh: Value,
    fresh2: Value,
    fresh3: Value,
    scratch: &mut FlattenScratch,
) -> Option<(Vec<Instruction>, Instruction)> {
    // Both polarities share the same structure: a bitwise tree of
    // comparison leaves against one operand. `Or` pairs with `Eq`; `And`
    // pairs with `Ne`.
    let (spec, cmp_op) = match inst {
        Instruction::BinOp {
            op: IrBinOp::Or, ..
        } => (FlattenSpec::EQ_OR, IrCmpOp::Eq),
        Instruction::BinOp {
            op: IrBinOp::And, ..
        } => (FlattenSpec::NE_AND, IrCmpOp::Ne),
        _ => return None,
    };
    let Instruction::BinOp {
        dest,
        op,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if *op != spec.tree || !ty.is_integer() {
        return None;
    }
    // Flatten both sides; they must test the same operand at the same type.
    scratch.leaves.clear();
    let (x, cty) = {
        let (x1, cty1) = flatten_tree(*lhs, defs, spec, scratch)?;
        let (x2, cty2) = flatten_tree(*rhs, defs, spec, scratch)?;
        if x1 != x2 || cty1 != cty2 {
            return None;
        }
        (x1, cty1)
    };
    if !spec.accepts_type(cty) {
        return None;
    }
    // The mask test is done at the comparison's width, which is where the
    // compared constants live, and its `0`/`1` result is re-tagged at the
    // carrier. A carrier of another width is therefore fine: a `0`/`1`
    // survives every integer re-tagging, and the re-tagging is what the
    // cast below does.
    if scratch.leaves.len() < 2 {
        return None;
    }

    // Sort and deduplicate the leaves.
    scratch.leaves.sort_by_key(|leaf| (leaf.1, leaf.2));
    scratch.leaves.dedup_by_key(|leaf| (leaf.1, leaf.2));
    if scratch.leaves.len() < 2 {
        return None;
    }
    // Collect the constants. An interval leaf is the set of the points it
    // spans, so it is expanded: the range merge's own output is an
    // interval, and a wider disjunction has to see through it. The
    // expansion is bounded, because an interval can be arbitrarily wide.
    scratch.constants.clear();
    for &(_, low, high) in &scratch.leaves {
        if low == high {
            scratch.constants.push(low);
            continue;
        }
        let width = high - low;
        if width >= MAX_LATTICE_POINTS {
            return None;
        }
        let count = width as usize + 1;
        if scratch.constants.len() + count > MAX_OR_TREE_NODES {
            return None;
        }
        scratch.constants.extend(low..=high);
    }
    // The expansion can make two leaves overlap, so the constants are
    // deduplicated before the lattice is tested.
    scratch.constants.sort_unstable();
    scratch.constants.dedup();
    if scratch.constants.len() < 2 {
        return None;
    }

    // The lattice: the constants must be the subsets of some mask, possibly
    // shifted by a base. The base is forced to be the smallest constant --
    // a lattice contains its own zero offset, and no other member is
    // smaller than the base -- and the offsets from it must be exactly the
    // complete subset lattice of the mask.
    let base = *scratch.constants.iter().min()?;
    for offset in scratch.constants.iter_mut() {
        *offset -= base;
    }
    let mask = subset_lattice_mask(&scratch.constants)?;
    let bits = cty.size() * 8;
    let ring_mask = u64::MAX >> (64 - bits);
    let not_mask = ring_mask ^ mask;

    // Two exact spellings of the same membership test.
    //
    // `base & mask == 0`: the base's bits lie outside the mask, so the set
    // is `base | subsets(mask)` and `(x & ~mask) == base` tests membership
    // with one AND and one comparison -- no subtraction, hence no overflow,
    // hence valid for a signed carrier as well.
    //
    // otherwise: the set is `base + subsets(mask)` and the test is
    // `(x - base) & ~mask == 0`, one subtraction more. `x - base` wraps for
    // `x < base`, which is defined for an unsigned carrier and undefined
    // for a signed one, so this form is unsigned-only.
    let disjoint = base & mask == 0;
    if !disjoint && !matches!(cty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) {
        return None;
    }

    // Allocate the temporaries: the AND needs one, the subtracting form
    // needs one more, and a carrier that differs from the comparison type
    // needs one more for the comparison whose result is re-tagged at the
    // carrier.
    let (and_dest, cmp_dest) = match (disjoint, cty == *ty) {
        (true, true) => (fresh, *dest),
        (true, false) => (fresh, fresh2),
        (false, true) => (fresh2, *dest),
        (false, false) => (fresh2, fresh3),
    };
    let mut prelude = Vec::with_capacity(3);
    if !disjoint {
        // `x - base` is modular: for `x < base` it wraps to a value whose
        // bits lie outside the mask, so the test is false there.
        prelude.push(Instruction::BinOp {
            dest: fresh,
            op: IrBinOp::Sub,
            lhs: Operand::Value(x),
            rhs: Operand::Const(IrConst::from_i64(base as i64, cty)),
            ty: cty,
        });
    }
    prelude.push(Instruction::BinOp {
        dest: and_dest,
        op: IrBinOp::And,
        lhs: Operand::Value(if disjoint { x } else { fresh }),
        rhs: Operand::Const(IrConst::from_i64(not_mask as i64, cty)),
        ty: cty,
    });
    // The comparison's right-hand side: the base when the base's bits are
    // outside the mask, zero when the subtraction already removed it.
    let cmp_rhs = if disjoint { base } else { 0 };
    let cmp = Instruction::Cmp {
        dest: cmp_dest,
        op: cmp_op,
        lhs: Operand::Value(and_dest),
        rhs: Operand::Const(IrConst::from_i64(cmp_rhs as i64, cty)),
        ty: cty,
    };
    if cty == *ty {
        Some((prelude, cmp))
    } else {
        // Re-tag the `0`/`1` result at the disjunction's carrier.
        let cast = Instruction::Cast {
            dest: *dest,
            src: Operand::Value(cmp_dest),
            from_ty: cty,
            to_ty: *ty,
        };
        prelude.push(cmp);
        Some((prelude, cast))
    }
}
