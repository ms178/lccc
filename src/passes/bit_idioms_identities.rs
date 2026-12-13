//! Ring identities that hold for every bit pattern of the operand type, so no
//! UB, no-wrap, range or dominance premise is needed:
//!
//! * `x % C` compared equal/different against `x` collapses to one wrapping
//!   add and one unsigned compare, because `x % C == x` exactly when `x / C`
//!   is zero.
//! * A min/max select saturated at the extreme value of its own signedness is
//!   the identity on the surviving operand, and a select whose condition an
//!   arm forces true keeps that arm whenever the other arm is zero on its
//!   zero. The or-chain (`(a | b | c) ? a : 0`), the zero test (`x ? x : 0`)
//!   and the nested boolean select (`(a != 0 || b) ? a : 0`) are all instances
//!   of the same two facts.
//! * `~(0 - x)` is `x - 1` and `0 - ~x` is `x + 1` in two's complement.
//! * `((x ^ m) >>u n) ^ m` with `m` the sign broadcast of `x` is `x >>s n`,
//!   the two's complement identity `x >>s n == ~(~x >>u n)`.
//! * A product by a value that is only ever `0` or `1` is `x` when that
//!   boolean is forced to `1` by a non-zero `x`, and the select `b ? x : 0`
//!   otherwise, which removes the multiplier and the `setcc` that fed it.
//! * `trunc_W(a op b)` for a ring op `op` (add/sub/mul/and/or/xor) is computed
//!   at width `W` directly: the low `W` bits of a ring result depend only on
//!   the low `W` bits of the operands, and the low `W` bits of either
//!   extension are the source bits, so `trunc_W(op(ext(x), c))` is `op(x, c)`
//!   in the ring of `2^W` residues. That removes the extension, the wide
//!   operation and the final truncation in one edit — `(short)((int)x - 1)`
//!   becomes a single narrow `sub` over the raw parameter.
//!
//! Each edit rewrites one consumer and leaves producers, memory and shared
//! users untouched. Nothing here inspects a loop, a block order or a dominator
//! tree, and nothing assumes a value is poison-free or in range: every rewrite
//! is an equality in the ring of `2^w` residues, which is exactly the
//! semantics the IR gives an integer type.
use super::*;
use std::cell::Cell;

/// Same authority contract as the other fold families: the whole sub-pass can
/// be switched off for A/B measurement and for bisecting a miscompile.
pub(super) fn disabled() -> bool {
    static FLAG: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_RING_IDENTITIES").is_some());
    *FLAG
}

fn ring_mask(ty: IrType) -> u64 {
    u64::MAX >> (64 - ty.size() * 8)
}

/// Inclusive ring bounds `[1 - |C|, |C| - 1]` of `{x : x / C == 0}`.
///
/// `|C|` is taken as a signed magnitude so that `C = INT_MIN`, whose negation
/// is not representable, still yields the window `[INT_MIN + 1, INT_MAX]`.
/// Both bounds stay inside the ring and the window never wraps the signed
/// range, so its unsigned span `2 * |C| - 2` is a plain signed distance.
fn quotient_zero_window(divisor: u64, ty: IrType) -> Option<(u64, u64)> {
    let w = ty.size() * 8;
    let mask = ring_mask(ty);
    let shift = 64 - w;
    let signed = ((divisor << shift) as i64) >> shift;
    // A zero divisor is division by zero and never reaches this fold.
    let magnitude = signed.unsigned_abs();
    if magnitude == 0 {
        return None;
    }
    debug_assert!(magnitude <= 1u64 << (w - 1));
    Some((
        1u64.wrapping_sub(magnitude) & mask,
        magnitude.wrapping_sub(1) & mask,
    ))
}

/// `x % C <op> x` for `Eq`/`Ne` becomes `(x + 1 - |C|) <=u 2 * |C| - 2` plus
/// its strict complement. Shifting the window down by its lower bound maps it
/// onto `0 ..= high - low`, and every remaining ring value lands above it, so
/// a single unsigned compare decides membership.
fn remainder_identity(
    dest: Value,
    op: IrCmpOp,
    lhs: Operand,
    rhs: Operand,
    ty: IrType,
    cx: &Context<'_>,
    fresh: Value,
) -> Option<Vec<Instruction>> {
    // `SRem` is signed arithmetic by definition, and lccc agrees with itself on
    // that only for signed types: the x86 backend lowers `SRem` to `idiv` for
    // every type, while the constant folder evaluates the operands as stored
    // (zero-extended for `U32`/`U64`). The front end never emits an unsigned
    // `SRem`, so requiring a signed type costs nothing and keeps this fold away
    // from the one shape where the two disagree.
    if !matches!(ty, IrType::I8 | IrType::I16 | IrType::I32 | IrType::I64) {
        return None;
    }
    let private = |x| matches!(x, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&1));
    let strict = match op {
        IrCmpOp::Eq => false,
        IrCmpOp::Ne => true,
        _ => return None,
    };
    for (value, other) in [(lhs, rhs), (rhs, lhs)] {
        let Some(Instruction::BinOp {
            op: IrBinOp::SRem,
            lhs: dividend,
            rhs: divisor,
            ty: word,
            ..
        }) = cx.def(value)
        else {
            // A constant or a parameter has no definition: try the other
            // operand order instead of abandoning the fold.
            continue;
        };
        if *word != ty || *dividend != other || !private(value) {
            continue;
        }
        let Operand::Const(c) = *divisor else {
            continue;
        };
        let (low, high) = quotient_zero_window(c.to_i128()? as u64, ty)?;
        let span = high.wrapping_sub(low) & ring_mask(ty);
        return Some(vec![
            bin(
                fresh,
                IrBinOp::Add,
                other,
                constant(low.wrapping_neg(), ty),
                ty,
            ),
            Instruction::Cmp {
                dest,
                op: if strict { IrCmpOp::Ugt } else { IrCmpOp::Ule },
                lhs: Operand::Value(fresh),
                rhs: constant(span, ty),
                ty,
            },
        ]);
    }
    None
}

/// The truth value the condition takes whenever `value` is non-zero.
///
/// `Some(true)` means `value != 0` forces the condition true, `Some(false)`
/// means it forces it false, `None` means the structure proves neither. An
/// or-tree over the value, or over `value != 0` tests, is forced true; a
/// zero test of the value, or of an or-tree over it, is forced false. The walk
/// is depth-capped so a shared DAG cannot be re-walked.
fn implied_condition_sense(
    node: Operand,
    value: Operand,
    ty: IrType,
    cx: &Context<'_>,
    budget: &Cell<u32>,
    depth: u8,
) -> Option<bool> {
    if depth == 0 || budget.get() == 0 {
        return None;
    }
    budget.set(budget.get() - 1);
    let zero = |op: Operand| matches!(op, Operand::Const(c) if c.to_i128() == Some(0));
    let value_nonzero_sense = |op: Operand, depth: u8| {
        if op == value {
            Some(true)
        } else {
            implied_condition_sense(op, value, ty, cx, budget, depth)
        }
    };
    match cx.def(node) {
        // An or-tree is non-zero as soon as one side is.
        Some(Instruction::BinOp {
            op: IrBinOp::Or,
            lhs,
            rhs,
            ty: word,
            ..
        }) if *word == ty => {
            for side in [*lhs, *rhs] {
                match implied_condition_sense(side, value, ty, cx, budget, depth - 1) {
                    Some(true) => return Some(true),
                    // An or is non-zero whenever any side is, so a side forced
                    // false says nothing about the whole.
                    Some(false) | None => {}
                }
            }
            None
        }
        Some(Instruction::Cmp {
            op,
            lhs,
            rhs,
            ty: word,
            ..
        }) if *word == ty && matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) => {
            for (probe, other) in [(*lhs, *rhs), (*rhs, *lhs)] {
                if !zero(other) {
                    continue;
                }
                if let Some(probe_nonzero) = value_nonzero_sense(probe, depth - 1) {
                    return Some(if *op == IrCmpOp::Ne {
                        probe_nonzero
                    } else {
                        !probe_nonzero
                    });
                }
            }
            None
        }
        // A select on a condition the value forces takes the arm that
        // condition picks, so its sense is that arm's own sense: `x ? 1 : rest`
        // is non-zero whenever `x` is.
        Some(Instruction::Select {
            cond,
            true_val,
            false_val,
            ..
        }) => {
            let arm = match implied_condition_sense(*cond, value, ty, cx, budget, depth - 1)? {
                true => *true_val,
                false => *false_val,
            };
            if value_nonzero_sense(arm, depth - 1) == Some(true) {
                Some(true)
            } else if matches!(arm, Operand::Const(c) if c.to_i128() != Some(0)) {
                Some(true)
            } else if matches!(arm, Operand::Const(c) if c.to_i128() == Some(0)) {
                Some(false)
            } else {
                None
            }
        }
        // A bare integer condition is a non-zero test of itself.
        _ if node == value => Some(true),
        _ => None,
    }
}

/// Every value of this expression is `0` or `1`, so a non-zero boolean is `1`.
///
/// The property is width-independent: a compare yields `0` or `1` in its own
/// type, and `copy`, any cast, and bitwise `and`/`or`/`xor` of two such values
/// preserve it for every width. A `not` does not — `~1` is all-ones — so it is
/// deliberately absent here; the front end's `!(c)` reaches this pass as a
/// compare with the opposite predicate.
fn zero_or_one(node: Operand, cx: &Context<'_>, budget: &Cell<u32>, depth: u8) -> bool {
    if let Operand::Const(c) = node {
        return matches!(c.to_i128(), Some(0) | Some(1));
    }
    if depth == 0 || budget.get() == 0 {
        return false;
    }
    budget.set(budget.get() - 1);
    match cx.def(node) {
        Some(Instruction::Cmp { .. }) => true,
        Some(Instruction::Copy { src, .. }) => zero_or_one(*src, cx, budget, depth - 1),
        Some(Instruction::Cast { src, .. }) => zero_or_one(*src, cx, budget, depth - 1),
        Some(Instruction::BinOp {
            op: IrBinOp::And | IrBinOp::Or | IrBinOp::Xor,
            lhs,
            rhs,
            ..
        }) => zero_or_one(*lhs, cx, budget, depth - 1) && zero_or_one(*rhs, cx, budget, depth - 1),
        Some(Instruction::Select {
            true_val,
            false_val,
            ..
        }) => {
            zero_or_one(*true_val, cx, budget, depth - 1)
                && zero_or_one(*false_val, cx, budget, depth - 1)
        }
        _ => false,
    }
}

/// `node` is zero whenever `value` is zero.
///
/// Only structural witnesses are admitted: the constant zero, the value
/// itself, and producers whose every zero input forces a zero output — a copy,
/// any cast, a select over zero-forcing arms, an `and` or a `mul` with one
/// zero-forcing side, and an `or`/`xor` with two.
fn zero_when_zero(
    node: Operand,
    value: Operand,
    cx: &Context<'_>,
    budget: &Cell<u32>,
    depth: u8,
) -> bool {
    if node == value || matches!(node, Operand::Const(c) if c.to_i128() == Some(0)) {
        return true;
    }
    if depth == 0 || budget.get() == 0 {
        return false;
    }
    budget.set(budget.get() - 1);
    let side = |op: Operand| zero_when_zero(op, value, cx, budget, depth - 1);
    match cx.def(node) {
        Some(Instruction::Copy { src, .. }) => side(*src),
        Some(Instruction::Cast { src, .. }) => side(*src),
        Some(Instruction::Select {
            true_val,
            false_val,
            ..
        }) => side(*true_val) && side(*false_val),
        Some(Instruction::BinOp {
            op: IrBinOp::And | IrBinOp::Mul,
            lhs,
            rhs,
            ..
        }) => side(*lhs) || side(*rhs),
        Some(Instruction::BinOp {
            op: IrBinOp::Or | IrBinOp::Xor,
            lhs,
            rhs,
            ..
        }) => side(*lhs) && side(*rhs),
        _ => false,
    }
}

/// Extreme ring value of a signedness that can never clamp a min or a max:
/// the maximum for a minimum and the minimum for a maximum. Selecting it means
/// the other arm always survives, for every bit pattern of the type.
fn saturating_extremum(min: bool, signed: bool, ty: IrType) -> u64 {
    let w = ty.size() * 8;
    let sign = 1u64 << (w - 1);
    match (min, signed) {
        (true, true) => sign - 1,
        (true, false) => ring_mask(ty),
        (false, true) => sign,
        (false, false) => 0,
    }
}

fn saturated_bound(
    inst: &Instruction,
    cx: &Context<'_>,
    budget: &Cell<u32>,
) -> Option<Vec<Instruction>> {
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
    if !scalar(*ty) {
        return None;
    }
    // The zero-arm identities below hold for any condition that a non-zero arm
    // forces true, so they are decided before the condition is required to be a
    // compare.
    for (arm, other) in [(*true_val, *false_val), (*false_val, *true_val)] {
        if matches!(arm, Operand::Const(c) if c.to_i128() == Some(0)) {
            continue;
        }
        let Some(sense) = implied_condition_sense(*cond, arm, *ty, cx, budget, 8) else {
            continue;
        };
        // The value selects itself only when the condition is the one a
        // non-zero value forces it to take. The other arm then has to be zero
        // whenever this one is, and the select is that value.
        if sense == (arm == *true_val) {
            if zero_when_zero(other, arm, cx, budget, 8) {
                return Some(copy(*dest, arm));
            }
        } else if matches!(other, Operand::Const(c) if c.to_i128() == Some(0)) {
            // The opposite sense sends every non-zero value to a zero arm, and
            // a zero value selects zero, so the whole select is constant zero.
            return Some(copy(*dest, constant(0, *ty)));
        }
    }

    let Instruction::Cmp {
        op,
        lhs,
        rhs,
        ty: word,
        ..
    } = cx.def(*cond)?
    else {
        return None;
    };
    if *word != *ty {
        return None;
    }
    // A zero test with a non-zero other arm is a real clamp (`x > 0 ? x : 0`),
    // not an identity, so it falls through to the range rules below.
    if matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
        return None;
    }

    let (less, signed) = match op {
        IrCmpOp::Ult | IrCmpOp::Ule => (true, false),
        IrCmpOp::Ugt | IrCmpOp::Uge => (false, false),
        IrCmpOp::Slt | IrCmpOp::Sle => (true, true),
        IrCmpOp::Sgt | IrCmpOp::Sge => (false, true),
        IrCmpOp::Eq | IrCmpOp::Ne => unreachable!(),
    };
    let min = if *true_val == *lhs && *false_val == *rhs {
        less
    } else if *true_val == *rhs && *false_val == *lhs {
        !less
    } else {
        return None;
    };
    let extremum = saturating_extremum(min, signed, *ty);
    for (bound, survivor) in [(*true_val, *false_val), (*false_val, *true_val)] {
        let Operand::Const(c) = bound else {
            continue;
        };
        if c.to_i128()? as u64 & ring_mask(*ty) == extremum {
            return Some(copy(*dest, survivor));
        }
    }
    None
}

/// Operand that is the all-ones broadcast of `x`'s sign bit, built either as
/// `0 - (x >>u w-1)` or as `x >>s w-1`. Both are `0` or `-1`, which is all the
/// shift identity below needs.
fn sign_broadcast(mask: Operand, x: Operand, ty: IrType, cx: &Context<'_>) -> bool {
    let width = ty.size() * 8;
    match cx.def(mask) {
        Some(Instruction::UnaryOp {
            op: IrUnaryOp::Neg,
            src: shifted,
            ty: word,
            ..
        }) if *word == ty => matches!(
            cx.def(*shifted),
            Some(Instruction::BinOp { op: IrBinOp::LShr, lhs, rhs, ty: word, .. })
                if *word == ty
                    && *lhs == x
                    && fixed_shift_count(*rhs, width) == Some(width as u32 - 1)
        ),
        Some(Instruction::BinOp {
            op: IrBinOp::AShr,
            lhs,
            rhs,
            ty: word,
            ..
        }) if *word == ty => *lhs == x && fixed_shift_count(*rhs, width) == Some(width as u32 - 1),
        _ => false,
    }
}

/// `((x ^ m) >>u n) ^ m` folds to `x >>s n` when `m` is `x`'s sign broadcast:
/// for a non-negative `x` the broadcast is zero and both shifts agree, for a
/// negative `x` it is all ones and the pair of xors is exactly the definition
/// of an arithmetic shift. Every step is bit-exact, so no signed-overflow or
/// poison premise is involved.
fn signed_shift_through_mask(inst: &Instruction, cx: &Context<'_>) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::Xor,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !scalar(*ty) {
        return None;
    }
    let uses = |x| matches!(x, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&1));
    for (masked, mask) in [(lhs, rhs), (rhs, lhs)] {
        // The mask must vanish with its two consumers, the two xors.
        if !matches!(mask, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&2)) {
            continue;
        }
        let Some(Instruction::BinOp {
            op: IrBinOp::LShr,
            lhs: inner,
            rhs: count,
            ty: word,
            ..
        }) = cx.def(*masked)
        else {
            continue;
        };
        if *word != *ty || !uses(*masked) {
            continue;
        }
        let Some(Instruction::BinOp {
            op: IrBinOp::Xor,
            lhs: a,
            rhs: b,
            ty: word,
            ..
        }) = cx.def(*inner)
        else {
            continue;
        };
        if *word != *ty || !uses(*inner) {
            continue;
        }
        for (x, shared) in [(a, b), (b, a)] {
            if shared != mask || !sign_broadcast(*mask, *x, *ty, cx) {
                continue;
            }
            return Some(vec![bin(*dest, IrBinOp::AShr, *x, *count, *ty)]);
        }
    }
    None
}

/// `x * b` with a `b` that is only ever `0` or `1`.
///
/// Two answers, in order of value:
///
/// * `b` is forced to `1` whenever `x` is non-zero (`x * (x || c)`, `x * !!x`).
///   A zero `x` gives zero whatever `b` is, so the product is `x`.
/// * otherwise the product is the select `b ? x : 0`, which the backend lowers
///   to a compare and a conditional move and never needs a multiplier.
///
/// Both need the boolean producer to disappear, so the factor must be private;
/// a factor with other consumers would keep its `setcc` and only add the
/// select.
fn boolean_multiply(
    inst: &Instruction,
    cx: &Context<'_>,
    budget: &Cell<u32>,
) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::Mul,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !scalar(*ty) {
        return None;
    }
    let private = |x| matches!(x, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&1));
    for (factor, value) in [(*lhs, *rhs), (*rhs, *lhs)] {
        if !matches!(value, Operand::Value(_)) || !zero_or_one(factor, cx, budget, 8) {
            continue;
        }
        if implied_condition_sense(factor, value, *ty, cx, budget, 8) == Some(true) {
            return Some(copy(*dest, value));
        }
        if private(factor) {
            return Some(vec![Instruction::Select {
                dest: *dest,
                cond: factor,
                true_val: value,
                false_val: constant(0, *ty),
                ty: *ty,
            }]);
        }
    }
    None
}

/// Lowest-set-bit isolation: `n - (n & (n - 1))` is `n & -n`.
///
/// `n & (n - 1)` clears the lowest set bit of `n`, so subtracting it back
/// from `n` leaves exactly that bit -- the lowest set bit, which in two's
/// complement is `n & -n`. Restricted to unsigned scalar carriers: the
/// bit-pattern identity also holds for signed values, but the negation is a
/// signed overflow (undefined behaviour in C) when the sign bit is set, and
/// the backends only emit the `neg`/`and` pair for unsigned sources. The
/// rewrite collapses the three-instruction chain (`n-1`, `n&(n-1)`, `n-...`)
/// into `neg` + `and`, matching GCC's `movl;negl;andl`. The inner `Sub` and
/// `And` lose their consumer here and are retired by DCE; the rewrite is
/// correct regardless of their remaining use count.
fn lowest_set_bit_sub(
    inst: &Instruction,
    cx: &Context<'_>,
    fresh: Value,
) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::Sub,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) {
        return None;
    }
    let Operand::Value(outer_n) = lhs else {
        return None;
    };
    let Operand::Value(and_v) = rhs else {
        return None;
    };
    let Instruction::BinOp {
        op: IrBinOp::And,
        lhs: Operand::Value(and_a),
        rhs: Operand::Value(and_b),
        ty: and_ty,
        ..
    } = cx.def(Operand::Value(*and_v))?
    else {
        return None;
    };
    // The `And` must carry the same unsigned carrier type as the outer
    // subtraction; a mixed-width or cast-staged `And` is a different
    // expression and must not be folded.
    if *and_ty != *ty {
        return None;
    }
    // `And` is commutative: one operand is `outer_n`, the other is the
    // `outer_n - 1` subtrahend, in either order (the IR emits `(n - 1) & n`).
    let sub_v = if *and_a == *outer_n {
        *and_b
    } else if *and_b == *outer_n {
        *and_a
    } else {
        return None;
    };
    let Instruction::BinOp {
        op: IrBinOp::Sub,
        lhs: Operand::Value(sub_lhs),
        rhs: sub_rhs,
        ty: sub_ty,
        ..
    } = cx.def(Operand::Value(sub_v))?
    else {
        return None;
    };
    // The inner subtraction must also be at the same unsigned carrier type.
    if *sub_ty != *ty {
        return None;
    }
    if *sub_lhs != *outer_n {
        return None;
    }
    if !matches!(sub_rhs, Operand::Const(c) if c.to_i128() == Some(1)) {
        return None;
    }
    Some(vec![
        Instruction::UnaryOp {
            dest: fresh,
            op: IrUnaryOp::Neg,
            src: Operand::Value(*outer_n),
            ty: *ty,
        },
        bin(
            *dest,
            IrBinOp::And,
            Operand::Value(*outer_n),
            Operand::Value(fresh),
            *ty,
        ),
    ])
}

/// `x - (x & 1)` -> `x & ~1` and `x + (x & 1)` -> `(x + 1) & ~1`.
///
/// Both are bit-exact over the whole unsigned ring and cost strictly fewer
/// instructions than the two-address mask/add sequence they replace:
///
/// * Sub: `x & 1` is 0 or 1. Clearing the low bit gives `x - (x & 1)` for
///   both cases — even `x` is unchanged, odd `x` drops by one. `x & ~1` is a
///   single AND; the originals cost an AND plus a MOV/SUB pair on two-address
///   x86 (`movl %x,%ebx; andl $1,%ebx; movl %x,%eax; subl %ebx,%eax`).
/// * Add: adding the low bit *is* rounding up to even, which is
///   `(x + 1) & ~1`. For even `x` the increment carries into bit 1 which the
///   mask clears back; for odd `x` the increment clears bit 0 and the mask is
///   a no-op. The originals cost AND + MOV/ADD; this costs ADD + AND with
///   `x`'s own register as the destination (no third value).
///
/// `~1` is materialised at the operation's own `ty` so the mask is exact for
/// every width (an `andl $-2` on a 32-bit value, `andq $-2` on 64-bit). The
/// identity only needs the mask to be a single low bit; requiring exactly
/// `1` keeps it obviously sound rather than generalising to `2^k - 1` masks
/// whose complement would need several bits cleared at once.
fn add_sub_low_bit_mask(
    inst: &Instruction,
    cx: &Context<'_>,
    fresh: Value,
) -> Option<Vec<Instruction>> {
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
    if !matches!(op, IrBinOp::Add | IrBinOp::Sub) {
        return None;
    }
    // Unsigned carriers wrap by definition, so both rewrites hold for every
    // input. Signed types are excluded outright rather than conditioned on
    // `-fwrapv`: `x + (x & 1)` as written can never overflow (it only ever
    // increases by one), while the rewrite's `x + 1` can -- it would
    // introduce UB into a defined signed program whenever `x == INT_MAX`.
    if !ty.is_unsigned() {
        return None;
    }
    let Operand::Value(x) = lhs else {
        return None;
    };
    let Operand::Value(and_v) = rhs else {
        return None;
    };
    let Instruction::BinOp {
        op: IrBinOp::And,
        lhs: and_a,
        rhs: and_b,
        ty: and_ty,
        ..
    } = cx.def(Operand::Value(*and_v))?
    else {
        return None;
    };
    // The `And` must carry the same unsigned carrier type; a cast-staged mask
    // is a different expression.
    if and_ty != ty {
        return None;
    }
    // `And` commutes: `x & 1` and `1 & x` are the same value.
    let mask = if and_a == &Operand::Value(*x) {
        and_b
    } else if and_b == &Operand::Value(*x) {
        and_a
    } else {
        return None;
    };
    // Exactly `1` -- the single low bit. A wider mask has a different
    // complement and is a different identity.
    if !matches!(mask, Operand::Const(c) if c.to_i128() == Some(1)) {
        return None;
    }
    // The `And` is about to lose its only consumer. Rewriting while it is
    // still live elsewhere would duplicate work; requiring single use lets the
    // dead-definition pass drop the orphaned `And` entirely (`x` itself stays
    // live, so it is never orphaned).
    if cx.uses.get(and_v.0 as usize) != Some(&1) {
        return None;
    }
    // `~1` at the operation's own width: `andl $-2` / `andq $-2`.
    let clear_low = Operand::Const(IrConst::from_i64(-2, *ty));
    match op {
        // `x - (x & 1)` == `x & ~1`, one instruction.
        IrBinOp::Sub => Some(vec![bin(
            *dest,
            IrBinOp::And,
            Operand::Value(*x),
            clear_low,
            *ty,
        )]),
        // `x + (x & 1)` == `(x + 1) & ~1`: increment first (the carry out of
        // bit 0 is exactly what the mask then clears), two instructions.
        _ => Some(vec![
            bin(
                fresh,
                IrBinOp::Add,
                Operand::Value(*x),
                Operand::Const(IrConst::from_i64(1, *ty)),
                *ty,
            ),
            bin(*dest, IrBinOp::And, Operand::Value(fresh), clear_low, *ty),
        ]),
    }
}

/// `x*y + y` -> `(x + 1) * y` (and the commutative mirror `y*x + y`,
/// `x*y + x`). Folds a mul-add pair into one add and one mul.
///
/// The identity is exact over every integer ring (distributivity), and it is
/// the shape two-address x86 backends cannot express cheaply: `x*y + x`
/// otherwise needs the product in one register, a copy, and a second add
/// (`imull %ebx,%edx; movl %edx,%eax; addl %ebx,%eax`). The factored form
/// keeps the recurrence in one register and lets the multiply's operand be a
/// memory reference: `addl $1,%eax; imull 8(%esp),%eax`.
///
/// Guarded to unsigned carriers for the same reason as
/// [`add_sub_low_bit_mask`]: the rewrite introduces `x + 1`, which is a new
/// overflow point that the original `x*y + y` reaches only for different
/// inputs. Under `-fwrapv` the ring closes and the fold is exact for signed
/// types too.
///
/// The multiply must have no other consumer, otherwise the avoided copy simply
/// reappears on the other path and the rewrite is a wash (the shared
/// expression would be recomputed — a pessimisation on the cold path).
fn factor_mul_add(inst: &Instruction, cx: &Context<'_>, fresh: Value) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::Add,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !(ty.is_unsigned() || cx.wrap_signed_overflow) {
        return None;
    }
    // `Add` commutes: try both orders to find the multiply, then the addend
    // must be one of the multiply's operands.
    let (mul_v, addend) = match (lhs, rhs) {
        (Operand::Value(a), b) => (*a, *b),
        (a, Operand::Value(b)) => (*b, *a),
        _ => return None,
    };
    let Instruction::BinOp {
        op: IrBinOp::Mul,
        lhs: mul_l,
        rhs: mul_r,
        ty: mul_ty,
        ..
    } = cx.def(Operand::Value(mul_v))?
    else {
        return None;
    };
    if mul_ty != ty {
        return None;
    }
    // The multiply is folded away, so it must not be live anywhere else.
    //
    // Read this as "the folded-in `Add` is the product's ONLY consumer",
    // which is not the same as `uses == 1`: in `p*31 + p` the addend is the
    // product's own left operand, so `p` is an operand of BOTH instructions
    // and the raw count is 2. Subtract the operand occurrences that belong to
    // the multiply itself. (Reading the raw count as a use count would leave
    // that shape unfolded -- correct, but it would silently skip the very
    // `x*y + y` form this fold exists for.)
    let Operand::Value(addend_value) = addend else {
        return None;
    };
    // `uses[addend]` counts the ADDEND's occurrences: the one matched above as
    // a `Mul` operand plus the one for the outer `Add`. A well-formed
    // `x*y + y` therefore has exactly 2. The product is NOT a useful key here
    // -- in this very shape it shares its value with the addend, because
    // `mul_dest` is a mutation target -- but the addend aliases the product's
    // multiplicand, so a third occurrence means the product is live outside
    // this expression and folding would recompute it.
    if cx.uses.get(addend_value.0 as usize).copied().unwrap_or(0) != 2 {
        return None;
    }
    // `And`-style commutativity: either multiply operand matching the addend
    // selects the other as the value to increment.
    let other = if mul_l == &addend {
        mul_r
    } else if mul_r == &addend {
        mul_l
    } else {
        return None;
    };
    Some(vec![
        bin(
            fresh,
            IrBinOp::Add,
            *other,
            Operand::Const(IrConst::from_i64(1, *ty)),
            *ty,
        ),
        // The product reads the incremented value, never `dest` itself:
        // `Mul { dest: d, lhs: Value(d) }` is a self-referential definition
        // (the value it defines is also one it reads), which later passes
        // happily re-simplify -- `p*31 + p` compiled to `imull %eax,%eax`,
        // i.e. `p*p`, a real miscompile caught by
        // divrem_pair_opposite_flavour. `fresh` carries the increment.
        bin(*dest, IrBinOp::Mul, Operand::Value(fresh), addend, *ty),
    ])
}

/// `d = a OP b` -> `d = b OP a`, for any commutative `OP`, when the swap lets
/// the machine form tie.
///
/// Every operator this accepts (`IrBinOp::is_commutative`: `Add`, `Mul`,
/// `And`, `Or`, `Xor`) commutes under the SAME wrapping the IR already gives
/// it -- the result is taken modulo `2^w` in `ty`, and each of these is
/// commutative in that ring for every `a`, `b`. The operand types are
/// unchanged, the value count and the def/use shape are unchanged (the
/// instruction is rewritten in place, not duplicated), so this is a pure
/// commutation with no effect on the program's meaning. `Sub`, the shifts and
/// the divisions are excluded by construction.
///
/// It exists because the two-address backend must pick ONE operand to be the
/// destination. Measured on i686, GCC 16.2 is 4 instructions for both orders
/// and the order is the entire difference:
///
///     u32 a1(u32 x, u32 y) { u32 t = x + 1u; return t * y; }
///         t * y : 8 insns, pushl %ebx, both params materialised
///         y * t : 5 insns, no frame
///     u32 b1(u32 x, u32 y) { u32 t = x * 3u; return t + y; }
///         t + y : 8 insns, the same shape on `Add`
///
/// The allocator's accumulator model makes the destination the accumulator,
/// so with the computed value as the lhs the result's home is a THIRD
/// register (`%ebx`) and the whole callee-saved dance follows. With a
/// PARAMETER first the destination can take that parameter's home and the
/// other parameter stays a folded memory operand.
///
/// 32-bit targets only: see the guard in the body for the measured x86-64
/// regression that makes the fold inapplicable there. On those targets only
/// the case with a PROVEN tie is taken: exactly one operand is a
/// parameter, and it belongs on the left (its home is the incoming register or
/// a slot address the addressing mode can read directly). Two non-parameter
/// operands are left alone -- swapping them would be a guess about which live
/// range the allocator can shorten, and this family does not guess.
fn canonicalize_commutative_operand_order(
    inst: &Instruction,
    cx: &Context<'_>,
) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op,
        lhs: Operand::Value(lhs),
        rhs: Operand::Value(rhs),
        ty,
    } = inst
    else {
        return None;
    };
    // A constant operand is handled by the strength-reduced emitter
    // (`leal`/`imul $c`/the immediate form); only register/register is ordered.
    if lhs == rhs || !op.is_commutative() || !scalar(*ty) {
        return None;
    }
    // 32-bit targets only. The benefit is a fact about the i686 accumulator
    // model (`%eax` is pinned and the allocator's pool is callee-saved, so a
    // destination that cannot tie to its lhs home buys a `%ebx` push). On
    // x86-64 `%rax` is an ordinary allocatable register, the two-address form
    // is already free to pick either operand, and commuting actively COSTS an
    // instruction: `u32 keep_shl(u32 x, u32 n) { return (x << n) | x; }` is
    // 5 instructions unswapped and 6 swapped, which is the regression
    // `tests/regression/check_bit_select_fold.sh` pinned. The same split the
    // bit-select recognizer makes for its own native widths.
    if !crate::common::types::target_is_32bit() {
        return None;
    }
    let is_param = |v: &Value| {
        matches!(
            cx.def(Operand::Value(*v)),
            Some(Instruction::ParamRef { .. })
        )
    };
    // Exactly one side a parameter: that is the case with a PROVEN home to
    // tie. Anything else is left alone. Rewriting two non-parameter operands
    // would be a guess about which live range the allocator can shorten, and
    // the identity family this lives in is judged on what it proves, not on
    // what it hopes: a speculative swap makes every negative test in this
    // module (`assert!(rewrite(..).is_none())` on a shape that must NOT fold)
    // fire, which is the same over-reach that hides real miscompiles.
    match (is_param(lhs), is_param(rhs)) {
        (false, true) => {}
        _ => return None,
    }
    Some(vec![bin(
        *dest,
        *op,
        Operand::Value(*rhs),
        Operand::Value(*lhs),
        *ty,
    )])
}

/// `(x >>u w-1) | 1` -> `1`, for any width `w`.
///
/// The shift moves the sign bit into bit 0, and the OR then forces that bit
/// set — so the result is the constant `1` regardless of `x`. (The
/// all-ones-broadcast spelling of the same value, `(x >>s w-1) | 1`, is `-1`
/// and is a different identity; only `LShr` is accepted here.)
///
/// This is the boolean "is `x` non-negative, as a 0/1 value" idiom and shows up
/// in overflow checks written as `(x >> 31) | 1`. Constant-folding it removes
/// the whole shift.
fn lshr_top_bit_or_one(inst: &Instruction, cx: &Context<'_>) -> Option<Vec<Instruction>> {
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
    if !matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::U64) {
        return None;
    }
    let width = ty.size() as i64 * 8;
    // `Or` commutes.
    for (shift_v, one) in [(lhs, rhs), (rhs, lhs)] {
        if !matches!(one, Operand::Const(c) if c.to_i128() == Some(1)) {
            continue;
        }
        let Operand::Value(shift_id) = shift_v else {
            continue;
        };
        let Some(Instruction::BinOp {
            op: IrBinOp::LShr,
            lhs: Operand::Value(_),
            rhs: Operand::Const(c),
            ty: shr_ty,
            ..
        }) = cx.def(Operand::Value(*shift_id))
        else {
            continue;
        };
        if *shr_ty != *ty {
            continue;
        }
        // `w - 1`: the only shift that lands the sign bit in bit 0.
        if c.to_i128() != Some((width - 1) as i128) {
            continue;
        }
        return Some(copy(*dest, constant(1, *ty)));
    }
    None
}

/// Re-express one wide ring operand at the truncating width `to_ty`.
///
/// An operand that is a widening `Cast` from `to_ty` collapses to its own
/// source: both extensions preserve the low bits, so the inner value already
/// *is* the operand at `to_ty`. A constant is re-typed to its low-`to_ty`
/// residue. Anything else is explicitly truncated into `tmp` — the caller
/// mints at most one such temporary, because `fold` receives exactly one
/// fresh value per edit. Returns `None` only for non-integer constants.
fn trunc_ring_operand(
    op: Operand,
    cx: &Context<'_>,
    from_ty: IrType,
    to_ty: IrType,
    tmp: Value,
) -> Option<(Operand, Option<Instruction>)> {
    match op {
        Operand::Const(c) => Some((constant(c.to_i128()? as u64, to_ty), None)),
        Operand::Value(_) => match cx.def(op) {
            // `to_ty` is strictly narrower than `from_ty` (the caller's law),
            // so a def whose source is at `to_ty` is a widening cast — drop
            // it in place; its low `to_ty` bits are the source's own bits.
            Some(Instruction::Cast {
                from_ty: f,
                src: raw,
                ..
            }) if *f == to_ty => Some((*raw, None)),
            _ => Some((
                Operand::Value(tmp),
                Some(Instruction::Cast {
                    dest: tmp,
                    src: op,
                    from_ty,
                    to_ty,
                }),
            )),
        },
    }
}

pub(super) fn fold(inst: &Instruction, cx: &Context<'_>, fresh: Value) -> Option<Vec<Instruction>> {
    if disabled() {
        return None;
    }
    // A private budget: the walks below are the only consumers, so a sibling
    // family that exhausted the shared visit counter cannot silently disable a
    // fold that a reader of this file expects to fire.
    let budget = Cell::new(4096u32);
    match inst {
        Instruction::Cmp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        } if scalar(*ty) => remainder_identity(*dest, *op, *lhs, *rhs, *ty, cx, fresh),
        Instruction::UnaryOp { dest, op, src, ty } if scalar(*ty) => {
            if !matches!(src, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&1)) {
                return None;
            }
            // The inner negation may sit behind a cast that the outer `Not`
            // commutes past: `~` is pure bitwise, so it commutes with
            // truncation (the kept bits flip either way) and with sign
            // extension (the sign the extension materialises is exactly the
            // bit `~` flips).  An *unsigned* extension does not commute —
            // `~` would have to flip the zero fill.  `Neg` never commutes
            // through a widening cast (`INT_MIN` breaks the equality), so the
            // peeled cast is rejected for the `(Neg, Not)` direction.
            let mut cast: Option<(IrType, IrType)> = None;
            let mut inner_src = *src;
            if let Instruction::Cast {
                from_ty,
                to_ty,
                src: mid,
                ..
            } = cx.def(*src)?
            {
                let from_bits = from_ty.size() * 8;
                let to_bits = to_ty.size() * 8;
                let narrows = from_bits > to_bits;
                let signed_ext = from_bits < to_bits
                    && matches!(
                        from_ty,
                        IrType::I8 | IrType::I16 | IrType::I32 | IrType::I64
                    );
                if *op != IrUnaryOp::Not || !(narrows || signed_ext) {
                    return None;
                }
                cast = Some((*from_ty, *to_ty));
                inner_src = *mid;
            }
            // The inner definition: a negation in either spelling — the
            // `Neg` unary op or `0 - x` as the front end spells `0 - (int)x`.
            let (inner_neg, operand, word) = match cx.def(inner_src)? {
                Instruction::UnaryOp {
                    op: IrUnaryOp::Neg,
                    src: v,
                    ty: w,
                    ..
                } => (true, *v, *w),
                Instruction::BinOp {
                    op: IrBinOp::Sub,
                    lhs,
                    rhs,
                    ty: w,
                    ..
                } if matches!(lhs, Operand::Const(c) if c.to_i128() == Some(0)) => (true, *rhs, *w),
                Instruction::UnaryOp {
                    op: IrUnaryOp::Not,
                    src: v,
                    ty: w,
                    ..
                } => (false, *v, *w),
                _ => return None,
            };
            let offset = match (op, inner_neg) {
                // `~(0 - x)` is `x - 1` in two's complement.
                (IrUnaryOp::Not, true) => 1u64.wrapping_neg(),
                // `0 - ~x` is `x + 1`; uncased only (see the peel above).
                (IrUnaryOp::Neg, false) if cast.is_none() => 1,
                _ => return None,
            };
            if word != cast.map(|(f, _)| f).unwrap_or(*ty) {
                return None;
            }
            match cast {
                None => Some(vec![bin(
                    *dest,
                    IrBinOp::Add,
                    operand,
                    constant(offset, *ty),
                    *ty,
                )]),
                Some((from_ty, to_ty)) => Some(vec![
                    bin(
                        fresh,
                        IrBinOp::Add,
                        operand,
                        constant(offset, from_ty),
                        from_ty,
                    ),
                    Instruction::Cast {
                        dest: *dest,
                        src: Operand::Value(fresh),
                        from_ty,
                        to_ty,
                    },
                ]),
            }
        }
        // ── Truncating ring consumer ────────────────────────────────────
        // `trunc_W(a op b)` with a ring `op` depends only on the low `W`
        // bits of both operands, and the low `W` bits of an extension are
        // the source bits, so a wide ring op whose single consumer truncates
        // computes at the narrow width directly: the extension and the wide
        // op die together with this cast. The op set is exactly the ring of
        // `2^W` residues — shifts and divides are NOT in it (the low bits of
        // a shift/divide depend on high bits or on the width itself).
        //
        // Byte results are excluded on purpose: the byte-truncating cast is
        // the pattern anchor of the byte-store vectorizers
        // (`vectorize_generator_map` matches `dst[i] = (u8)F(i)` through that
        // cast and packs the wide lanes), and consuming the anchor here
        // silently declines those loops — the generator-map gate fails on the
        // trace count while the runtime stays correct. No measured win needs
        // the byte form (the 32-probe audit's improvements are 16/32/64-bit),
        // so the cast stays for its vectorizer consumers.
        Instruction::Cast {
            dest,
            from_ty,
            to_ty,
            src,
        } if scalar(*from_ty)
            && scalar(*to_ty)
            && from_ty.size() > to_ty.size()
            && !matches!(to_ty, IrType::I8 | IrType::U8) =>
        {
            // Single-consumer law, as in the UnaryOp arm: the wide BinOp must
            // die with this truncation or the rewrite would duplicate it.
            if !matches!(src, Operand::Value(v) if cx.uses.get(v.0 as usize) == Some(&1)) {
                return None;
            }
            let (op, lhs, rhs) = match cx.def(*src)? {
                Instruction::BinOp {
                    op, lhs, rhs, ty, ..
                } if *ty == *from_ty
                    && matches!(
                        op,
                        IrBinOp::Add
                            | IrBinOp::Sub
                            | IrBinOp::Mul
                            | IrBinOp::And
                            | IrBinOp::Or
                            | IrBinOp::Xor
                    ) =>
                {
                    (*op, *lhs, *rhs)
                }
                _ => return None,
            };
            // Signed Add/Sub/Mul may move to the narrow type only under
            // `-fwrapv`. The wide original is defined on inputs whose narrow
            // evaluation overflows (e.g. `i16` 20000 + 20000 fits the `i32`
            // promotion the C abstract machine computes first), so rewriting
            // it to a wrapping-at-`to_ty` operation would introduce UB into a
            // defined program -- and later no-wrap consumers (the GEP index
            // peel's `scale_ring_is_linear`) actively exploit that assumption.
            // Bitwise ops never overflow and unsigned types always wrap, so
            // the guard is exactly this op/signedness/policy triple.
            if matches!(op, IrBinOp::Add | IrBinOp::Sub | IrBinOp::Mul)
                && !to_ty.is_unsigned()
                && !cx.wrap_signed_overflow
            {
                return None;
            }
            let (lhs, ltmp) = trunc_ring_operand(lhs, cx, *from_ty, *to_ty, fresh)?;
            // Exactly one fresh value per edit: bail if both sides need a
            // truncation temporary rather than minting a colliding Value.
            let (rhs, rtmp) = match (ltmp.is_some(), rhs) {
                (false, rhs) => trunc_ring_operand(rhs, cx, *from_ty, *to_ty, fresh)?,
                (true, Operand::Const(_)) => trunc_ring_operand(rhs, cx, *from_ty, *to_ty, fresh)?,
                (true, Operand::Value(_)) => return None,
            };
            let mut out = Vec::with_capacity(2);
            out.extend(ltmp);
            out.extend(rtmp);
            out.push(bin(*dest, op, lhs, rhs, *to_ty));
            Some(out)
        }
        Instruction::BinOp { .. } => signed_shift_through_mask(inst, cx)
            .or_else(|| boolean_multiply(inst, cx, &budget))
            .or_else(|| add_sub_low_bit_mask(inst, cx, fresh))
            .or_else(|| factor_mul_add(inst, cx, fresh))
            .or_else(|| canonicalize_commutative_operand_order(inst, cx))
            .or_else(|| lshr_top_bit_or_one(inst, cx))
            .or_else(|| lowest_set_bit_sub(inst, cx, fresh)),
        _ => saturated_bound(inst, cx, &budget),
    }
}

#[cfg(test)]
#[path = "bit_idioms_identities_tests.rs"]
mod tests;
