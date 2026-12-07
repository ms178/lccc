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

/// Flatten one side of an `Or` into unsigned points and ranges over one value.
///
/// Returns the tested operand `x`, the common unsigned operand type `cty`, and
/// each leaf's `(result, low, high)`. Besides equality leaves, accept unsigned
/// `Ule` range predicates (including the `(x - low) <= span` form emitted by
/// this fold) and same-width integer casts of boolean leaves. That lets a later,
/// wider OR continue folding after an earlier child was rewritten during the
/// scan or a simplification removed its zero subtraction (for example,
/// `(x == 0 || x == 1) || x == 2`).
///
/// Any other comparison, a non-comparison, a different tested operand, or a
/// signed/non-scalar range declines the whole side. The bounded iterative
/// walk avoids recursion on long source-level OR chains.
fn flatten_eq_or(
    op: Operand,
    defs: &[Option<Instruction>],
) -> Option<(Value, IrType, Vec<(Value, u64, u64)>)> {
    let Operand::Value(root) = op else {
        return None;
    };
    let mut pending = vec![root];
    let mut visited = HashSet::new();
    let mut common_operand = None;
    let mut leaves = Vec::new();

    while let Some(value) = pending.pop() {
        if visited.contains(&value.0) {
            continue;
        }
        if visited.len() >= MAX_OR_TREE_NODES {
            return None;
        }
        let inst = defs.get(value.0 as usize).and_then(Option::as_ref)?;
        visited.insert(value.0);
        match inst {
            Instruction::Cmp {
                dest,
                op: IrCmpOp::Eq,
                lhs: Operand::Value(x),
                rhs: Operand::Const(c),
                ty,
            } if *dest == value
                && matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) =>
            {
                // Interpret the constant in the comparison's unsigned ring.
                // In particular, a U64 value with its high bit set is stored
                // as a negative I64 carrier but remains a valid U64 constant.
                let constant = const_in_ring(Operand::Const(*c), ty.size() * 8)?;
                if let Some((old_x, old_ty)) = common_operand {
                    if old_x != *x || old_ty != *ty {
                        return None;
                    }
                } else {
                    common_operand = Some((*x, *ty));
                }
                leaves.push((*dest, constant, constant));
            }
            Instruction::Cmp {
                dest,
                op: IrCmpOp::Ule,
                lhs: Operand::Value(sub),
                rhs: Operand::Const(span),
                ty,
            } if *dest == value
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
                leaves.push((*dest, low, high));
            }
            Instruction::BinOp {
                dest,
                op: IrBinOp::Or,
                lhs: Operand::Value(lhs),
                rhs: Operand::Value(rhs),
                ty,
            } if *dest == value && ty.is_integer() => {
                // The IR is in SSA form, so shared subtrees are harmless and
                // visited once. The explicit worklist avoids stack growth for
                // long source-level OR chains.
                pending.push(*rhs);
                pending.push(*lhs);
            }
            Instruction::Cast {
                dest,
                src: Operand::Value(src),
                from_ty,
                to_ty,
            } if *dest == value
                && from_ty.is_integer()
                && to_ty.is_integer()
                && from_ty.size() == to_ty.size() =>
            {
                // Equality/range results are 0 or 1, so a same-width signed-
                // versus-unsigned carrier cast preserves the bit pattern.
                pending.push(*src);
            }
            _ => return None,
        }
    }

    let (x, cty) = common_operand?;
    Some((x, cty, leaves))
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
    let (x, cty, mut leaves) = {
        let (x1, cty1, l1) = flatten_eq_or(*lhs, defs)?;
        let (x2, cty2, l2) = flatten_eq_or(*rhs, defs)?;
        if x1 != x2 || cty1 != cty2 {
            return None;
        }
        let mut l = l1;
        l.extend(l2);
        (x1, cty1, l)
    };
    // The range test is unsigned; the carrier must match the operand width so
    // the `0`/`1` results are bit-identical where they meet.
    if !matches!(cty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) {
        return None;
    }
    if cty.size() != ty.size() {
        return None;
    }
    if leaves.len() < 2 {
        return None;
    }

    // Sort and deduplicate identical intervals. Adjacent or overlapping
    // intervals form one maximal run; remember that at least one merge took
    // place so a pre-existing range OR an unrelated singleton is not
    // needlessly reconstructed on every pass iteration.
    leaves.sort_by_key(|leaf| (leaf.1, leaf.2));
    leaves.dedup_by_key(|leaf| (leaf.1, leaf.2));
    if leaves.len() < 2 {
        return None;
    }
    let mut runs: Vec<(u64, u64, Value)> = Vec::new();
    let mut merged_any = false;
    for (leaf, low, high) in leaves {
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
        // The singleton's comparison is emitted at `cty` (unsigned); mixing it
        // into an `Or` at a different carrier would produce a type-inconsistent
        // instruction. Unlike the `[]` arm, there is no cast fallback here, so
        // decline when the signedness (or any other type mismatch) differs.
        [sing] => {
            if cty != *ty {
                return None;
            }
            let sing_dest = *sing;
            let or = Instruction::BinOp {
                dest: *dest,
                op: IrBinOp::Or,
                lhs: Operand::Value(fresh2),
                rhs: Operand::Value(sing_dest),
                ty: *ty,
            };
            Some((vec![sub, range_cmp], or))
        }
        // The guard above caps singletons at one; anything else declines.
        _ => None,
    }
}

/// Flatten one side of an `And` into inequality leaves over one value.
///
/// The mirror of [`flatten_eq_or`]: walks an `And` tree collecting every
/// `Cmp { op: Ne, lhs: Value(x), rhs: Const(c) }` leaf. All leaves must test
/// the same operand `x` at the same unsigned scalar type. Same-width integer
/// casts of boolean leaves are transparent (a `0`/`1` value keeps its
/// zero-ness through any integer cast). Range predicates are NOT accepted:
/// a `Ne` test against a non-zero constant has no interval form.
fn flatten_ne_and(
    op: Operand,
    defs: &[Option<Instruction>],
) -> Option<(Value, IrType, Vec<(Value, u64, u64)>)> {
    let Operand::Value(root) = op else {
        return None;
    };
    let mut pending = vec![root];
    let mut visited = HashSet::new();
    let mut common_operand = None;
    let mut leaves = Vec::new();

    while let Some(value) = pending.pop() {
        if visited.contains(&value.0) {
            continue;
        }
        if visited.len() >= MAX_OR_TREE_NODES {
            return None;
        }
        let inst = defs.get(value.0 as usize).and_then(Option::as_ref)?;
        visited.insert(value.0);
        match inst {
            Instruction::Cmp {
                dest,
                op: IrCmpOp::Ne,
                lhs: Operand::Value(x),
                rhs: Operand::Const(c),
                ty,
            } if *dest == value
                && matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) =>
            {
                let constant = const_in_ring(Operand::Const(*c), ty.size() * 8)?;
                if let Some((old_x, old_ty)) = common_operand {
                    if old_x != *x || old_ty != *ty {
                        return None;
                    }
                } else {
                    common_operand = Some((*x, *ty));
                }
                leaves.push((*dest, constant, constant));
            }
            Instruction::BinOp {
                dest,
                op: IrBinOp::And,
                lhs: Operand::Value(lhs),
                rhs: Operand::Value(rhs),
                ty,
            } if *dest == value && ty.is_integer() => {
                pending.push(*rhs);
                pending.push(*lhs);
            }
            Instruction::Cast {
                dest,
                src: Operand::Value(src),
                from_ty,
                to_ty,
            } if *dest == value
                && from_ty.is_integer()
                && to_ty.is_integer()
                && from_ty.size() == to_ty.size() =>
            {
                pending.push(*src);
            }
            _ => return None,
        }
    }

    let (x, cty) = common_operand?;
    Some((x, cty, leaves))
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
/// complete subset lattice of mask `M` collapses to `(x & ~M) == 0`.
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
/// The rewrite is restricted to unsigned scalar carriers (same guard as the
/// range merge: the `~M` constant and the `0`/`1` result are bit-identical
/// at the operand width). A signed carrier would need the same signedness
/// cast the range merge's `[]` arm applies.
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
) -> Option<(Vec<Instruction>, Instruction)> {
    // Both polarities share the same structure: a bitwise tree of
    // comparison leaves against one operand. `Or` pairs with `Eq`; `And`
    // pairs with `Ne`.
    let (tree_op, cmp_op) = match inst {
        Instruction::BinOp {
            op: IrBinOp::Or, ..
        } => (IrBinOp::Or, IrCmpOp::Eq),
        Instruction::BinOp {
            op: IrBinOp::And, ..
        } => (IrBinOp::And, IrCmpOp::Ne),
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
    if *op != tree_op || !ty.is_integer() {
        return None;
    }
    // Flatten both sides with the polarity-appropriate walker.
    let (x, cty, mut leaves) = match tree_op {
        IrBinOp::Or => {
            let (x1, cty1, l1) = flatten_eq_or(*lhs, defs)?;
            let (x2, cty2, l2) = flatten_eq_or(*rhs, defs)?;
            if x1 != x2 || cty1 != cty2 {
                return None;
            }
            let mut l = l1;
            l.extend(l2);
            (x1, cty1, l)
        }
        IrBinOp::And => {
            let (x1, cty1, l1) = flatten_ne_and(*lhs, defs)?;
            let (x2, cty2, l2) = flatten_ne_and(*rhs, defs)?;
            if x1 != x2 || cty1 != cty2 {
                return None;
            }
            let mut l = l1;
            l.extend(l2);
            (x1, cty1, l)
        }
        _ => return None,
    };
    if !matches!(cty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) {
        return None;
    }
    if cty.size() != ty.size() {
        return None;
    }
    if leaves.len() < 2 {
        return None;
    }

    // Sort and deduplicate. The mask fold needs all constants to be
    // singletons (low == high); a range leaf would mean the constants are
    // not a pure subset lattice.
    leaves.sort_by_key(|leaf| (leaf.1, leaf.2));
    leaves.dedup_by_key(|leaf| (leaf.1, leaf.2));
    if leaves.len() < 2 {
        return None;
    }
    // Collect the constants and verify they are all singletons.
    let mut constants = Vec::with_capacity(leaves.len());
    for &(_, low, high) in &leaves {
        if low != high {
            return None; // A range leaf is not a subset-lattice constant.
        }
        constants.push(low);
    }

    let mask = subset_lattice_mask(&constants)?;
    let bits = cty.size() * 8;
    let ring_mask: u64 = u64::MAX >> (64 - bits);
    let not_mask = ring_mask ^ mask;

    let and_inst = Instruction::BinOp {
        dest: fresh,
        op: IrBinOp::And,
        lhs: Operand::Value(x),
        rhs: Operand::Const(IrConst::from_i64(not_mask as i64, cty)),
        ty: cty,
    };
    let cmp_dest = if cty == *ty { *dest } else { fresh2 };
    let cmp = Instruction::Cmp {
        dest: cmp_dest,
        op: cmp_op,
        lhs: Operand::Value(fresh),
        rhs: Operand::Const(IrConst::from_i64(0, cty)),
        ty: cty,
    };
    if cty == *ty {
        Some((vec![and_inst], cmp))
    } else {
        // Re-tag the `0`/`1` result at the disjunction's carrier.
        let cast = Instruction::Cast {
            dest: *dest,
            src: Operand::Value(fresh2),
            from_ty: cty,
            to_ty: *ty,
        };
        Some((vec![and_inst, cmp], cast))
    }
}
