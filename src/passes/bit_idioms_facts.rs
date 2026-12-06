//! Bounded scalar reductions distilled from the scalar facts LLVM cohort.
//! All edits replace a consumer with an equivalent pure expression. Producers,
//! memory operations and shared users are untouched; no LLVM poison/no-wrap
//! flags are assumed. This runs inside the existing bit_idioms policy.
use super::*;

// A count is not a ring operand: reject a wide literal before narrowing.
fn fixed_shift_count(op: Operand, width: usize) -> Option<u32> {
    let Operand::Const(c) = op else {
        return None;
    };
    let n = u32::try_from(c.to_i128()?).ok()?;
    (n < width as u32).then_some(n)
}

/// Whether two scalar types describe the SAME fixed-width bit ring.
///
/// The bit-fact lattice is a pair of masks `(known_zero, known_one)` over a
/// width. Signedness changes how `Cmp` interprets those bits; it does not
/// change the bits, `const_in_ring`, bitwise `And`/`Or`/`Xor`, or a Boolean
/// `Cmp` result. A range-gated same-width signedness `Cast` can therefore be
/// elided (see `simplify::cast_sign_range_fold`) while leaving a `U32`
/// producer feeding an `I32`-typed comparison. Requiring exact `IrType`
/// equality there silently loses every bit fact derived from that producer.
///
/// This predicate is deliberately NOT a value-preservation or ABI predicate.
/// `IrType::cast_preserves_integer_value` must still reject a same-width
/// signedness reinterpretation before later widening: `(I64)(I32)0xffffffff`
/// and `(I64)(U32)0xffffffff` are different values. Here we only normalize
/// the label used to inspect an ALREADY-PRODUCED bit pattern. `scalar` also
/// keeps 128-bit and floating-point rings out of this bounded analysis.
pub(super) fn same_width_scalar(a: IrType, b: IrType) -> bool {
    scalar(a) && scalar(b) && a.size() == b.size()
}

struct Facts(Vec<(Operand, usize, u64, u64)>);
struct Context<'a> {
    defs: &'a [Option<Instruction>],
    uses: &'a [u32],
    visits: std::cell::Cell<usize>,
    disable_logic: bool,
    /// `-fwrapv`: signed overflow wraps. A ring rewrite that moves a signed
    /// Add/Sub/Mul to a narrower type may only fire under this policy --
    /// otherwise the narrow operation would overflow on inputs whose wide
    /// original was defined, introducing UB into a defined program.
    wrap_signed_overflow: bool,
}
impl Context<'_> {
    fn def(&self, op: Operand) -> Option<&Instruction> {
        let left = self.visits.get().checked_sub(1)?;
        self.visits.set(left);
        let Operand::Value(v) = op else { return None };
        self.defs.get(v.0 as usize)?.as_ref()
    }
    fn binary(&self, op: Operand, want: IrBinOp, ty: IrType) -> Option<(Operand, Operand)> {
        match self.def(op)? {
            Instruction::BinOp {
                op,
                lhs,
                rhs,
                ty: t,
                ..
            } if *op == want && same_width_scalar(*t, ty) => Some((*lhs, *rhs)),
            _ => None,
        }
    }
    fn with_const(&self, op: Operand, want: IrBinOp, ty: IrType) -> Option<(Operand, u64)> {
        let (a, b) = self.binary(op, want, ty)?;
        let w = ty.size() * 8;
        const_in_ring(b, w)
            .map(|c| (a, c))
            .or_else(|| const_in_ring(a, w).map(|c| (b, c)))
    }
    fn boolean(&self, mut op: Operand) -> Option<Operand> {
        for _ in 0..16 {
            match self.def(op)? {
                Instruction::Copy { src, .. } => op = *src,
                Instruction::Cast {
                    src,
                    from_ty,
                    to_ty,
                    ..
                } if from_ty.is_integer() && to_ty.is_integer() => op = *src,
                Instruction::Cmp { .. } => return Some(op),
                _ => return None,
            }
        }
        None
    }
    fn known(&self, op: Operand, ty: IrType, facts: &Facts, depth: u8) -> (u64, u64) {
        let w = ty.size() * 8;
        let mask = u64::MAX >> (64 - w);
        if let Some(c) = const_in_ring(op, w) {
            return ((!c & mask), c);
        }
        let mut bits = (0, 0);
        for &(x, b, z, o) in &facts.0 {
            if x == op && b == w {
                bits.0 |= z;
                bits.1 |= o;
            }
        }
        if depth == 0 {
            return bits;
        }
        let derived = match self.def(op) {
            Some(Instruction::Copy { src, .. }) => self.known(*src, ty, facts, depth - 1),
            // An integer conversion moves bits and invents none. The low bits
            // are the source's; what a widening adds is zeros for an unsigned
            // source and copies of its top bit for a signed one (the source
            // is read at `from_ty` and extended by that type's signedness:
            // `constant_fold::fold_cast`). `ctz((int)(x | 1))` and
            // `__builtin_ffs(x | 1)` reach their operand through one.
            Some(Instruction::Cast {
                src,
                from_ty,
                to_ty,
                ..
            }) if same_width_scalar(*to_ty, ty) && scalar(*from_ty) => {
                let from_w = from_ty.size() * 8;
                let from_mask = u64::MAX >> (64 - from_w);
                let a = self.known(*src, *from_ty, facts, depth - 1);
                let (zero, one) = (a.0 & from_mask, a.1 & from_mask);
                if from_w >= w {
                    (zero & mask, one & mask)
                } else if from_ty.is_signed() {
                    let (added, top) = (mask ^ from_mask, 1u64 << (from_w - 1));
                    (
                        zero | if zero & top != 0 { added } else { 0 },
                        one | if one & top != 0 { added } else { 0 },
                    )
                } else {
                    (zero | (mask ^ from_mask), one)
                }
            }
            Some(Instruction::Select {
                cond,
                true_val,
                false_val,
                ty: t,
                ..
            }) if same_width_scalar(*t, ty) => match self.truth(*cond, facts, depth - 1) {
                Some(true) => self.known(*true_val, ty, facts, depth - 1),
                Some(false) => self.known(*false_val, ty, facts, depth - 1),
                None => {
                    let tb = self.known(*true_val, ty, facts, depth - 1);
                    let fb = self.known(*false_val, ty, facts, depth - 1);
                    (tb.0 & fb.0, tb.1 & fb.1)
                }
            },
            Some(Instruction::UnaryOp { op, ty: t, .. }) if same_width_scalar(*t, ty) => {
                match op {
                    IrUnaryOp::Parity => (mask ^ 1, 0),
                    IrUnaryOp::Popcount
                    | IrUnaryOp::Clz
                    | IrUnaryOp::ClzNonZero
                    | IrUnaryOp::Ctz
                    | IrUnaryOp::CtzNonZero => {
                        // The back ends scan at the operation's own `ty` (the
                        // mnemonic is chosen from it), so that width -- `w`,
                        // which `same_width_scalar` made equal to it -- is the
                        // bound on the count. The type of whatever produced
                        // the source is not: a narrower source reaches the
                        // scan extended, and a 64-bit CLZ of a value that was
                        // computed in 32 bits can still answer 63.
                        let sw = w;
                        let max_val = match op {
                            IrUnaryOp::ClzNonZero | IrUnaryOp::CtzNonZero => sw.saturating_sub(1),
                            _ => sw,
                        } as u64;
                        let bits_used = 64 - max_val.leading_zeros();
                        let low_mask = if bits_used >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits_used) - 1
                        };
                        ((mask ^ (low_mask & mask)) & mask, 0)
                    }
                    _ => (0, 0),
                }
            }
            Some(Instruction::BinOp {
                op,
                lhs,
                rhs,
                ty: t,
                ..
            }) if same_width_scalar(*t, ty) => {
                let a = self.known(*lhs, ty, facts, depth - 1);
                let b = self.known(*rhs, ty, facts, depth - 1);
                match op {
                    IrBinOp::And => (a.0 | b.0, a.1 & b.1),
                    IrBinOp::Or => (a.0 & b.0, a.1 | b.1),
                    IrBinOp::Xor => ((a.0 & b.0) | (a.1 & b.1), (a.0 & b.1) | (a.1 & b.0)),
                    IrBinOp::LShr | IrBinOp::Shl if fixed_shift_count(*rhs, w).is_some() => {
                        let n = fixed_shift_count(*rhs, w).unwrap_or(0);
                        if *op == IrBinOp::LShr {
                            ((a.0 >> n) | (mask ^ (mask >> n)), a.1 >> n)
                        } else {
                            (
                                ((a.0 << n) | (mask ^ ((mask << n) & mask))) & mask,
                                (a.1 << n) & mask,
                            )
                        }
                    }
                    IrBinOp::AShr if fixed_shift_count(*rhs, w).is_some() => {
                        let n = fixed_shift_count(*rhs, w).unwrap_or(0);
                        let sign_bit = 1u64 << (w - 1);
                        let fill = mask ^ (mask >> n);
                        if (a.0 & sign_bit) != 0 {
                            ((a.0 >> n) | fill, a.1 >> n)
                        } else if (a.1 & sign_bit) != 0 {
                            (a.0 >> n, (a.1 >> n) | fill)
                        } else {
                            (a.0 >> n, a.1 >> n)
                        }
                    }
                    IrBinOp::Add | IrBinOp::Sub if a.0 | a.1 == mask && b.0 | b.1 == mask => {
                        let n = if *op == IrBinOp::Add {
                            a.1.wrapping_add(b.1)
                        } else {
                            a.1.wrapping_sub(b.1)
                        } & mask;
                        (!n & mask, n)
                    }
                    IrBinOp::Add => {
                        let max_a = mask & !a.0;
                        let max_b = mask & !b.0;
                        let upper_zero = match max_a.checked_add(max_b) {
                            Some(0) => mask,
                            Some(max_sum) if max_sum < mask => {
                                let width_needed = 64 - max_sum.leading_zeros();
                                if width_needed >= 64 {
                                    0
                                } else {
                                    !((1u64 << width_needed) - 1) & mask
                                }
                            }
                            _ => 0,
                        };
                        let both_zero = a.0 & b.0 & mask;
                        let tz = (!both_zero).trailing_zeros();
                        let low_zero = if tz >= 64 { u64::MAX } else { (1u64 << tz) - 1 } & mask;
                        (upper_zero | low_zero, 0)
                    }
                    _ => (0, 0),
                }
            }
            _ => (0, 0),
        };
        (bits.0 | derived.0, bits.1 | derived.1)
    }
    fn value(&self, op: Operand, ty: IrType, facts: &Facts) -> Option<u64> {
        let (z, o) = self.known(op, ty, facts, 8);
        (z | o == u64::MAX >> (64 - ty.size() * 8)).then_some(o)
    }
    fn truth(&self, op: Operand, facts: &Facts, depth: u8) -> Option<bool> {
        if depth == 0 {
            return None;
        }
        if let Operand::Const(c) = op {
            return c.to_i128().map(|n| n != 0);
        }
        match self.def(op)? {
            Instruction::Copy { src, .. } => self.truth(*src, facts, depth - 1),
            Instruction::Cast {
                src,
                from_ty,
                to_ty,
                ..
            } if from_ty.is_integer() && to_ty.is_integer() && self.boolean(*src).is_some() => {
                self.truth(*src, facts, depth - 1)
            }
            Instruction::Cmp {
                op, lhs, rhs, ty, ..
            } if scalar(*ty) => {
                if let Some(result) = count_observe::comparison(self, *op, *lhs, *rhs, *ty, facts) {
                    return Some(result);
                }
                let a = self.known(*lhs, *ty, facts, 8);
                let b = self.known(*rhs, *ty, facts, 8);
                if matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
                    if ((a.0 & b.1) | (a.1 & b.0)) != 0 {
                        return Some(*op == IrCmpOp::Ne);
                    }
                } else {
                    // An ordering is monotone in each operand, one way in
                    // the left and the other way in the right. Over the box
                    // the known bits span it is therefore largest at one of
                    // (least, greatest) and (greatest, least) and smallest
                    // at the other: where the two agree, every pair does.
                    // `(x & 7) < 8`, `(x | 8) >= 8`, `(x | INT_MIN) < 0`.
                    let w = ty.size() * 8;
                    let signed = matches!(
                        op,
                        IrCmpOp::Slt | IrCmpOp::Sle | IrCmpOp::Sgt | IrCmpOp::Sge
                    );
                    let (a_least, a_greatest) = extremes(a, w, signed);
                    let (b_least, b_greatest) = extremes(b, w, signed);
                    let decided = compare(*op, a_least, b_greatest, w);
                    if decided == compare(*op, a_greatest, b_least, w) {
                        return Some(decided);
                    }
                }
                let a = self.value(*lhs, *ty, facts)?;
                let b = self.value(*rhs, *ty, facts)?;
                Some(compare(*op, a, b, ty.size() * 8))
            }
            Instruction::BinOp {
                op: IrBinOp::And,
                lhs,
                rhs,
                ..
            } => {
                let a = self.truth(*lhs, facts, depth - 1);
                let b = self.truth(*rhs, facts, depth - 1);
                if a == Some(false) || b == Some(false) {
                    Some(false)
                } else if a == Some(true)
                    && b == Some(true)
                    && boolean_tree(*lhs, self, 8)
                    && boolean_tree(*rhs, self, 8)
                {
                    // Two true Booleans are both 1. Two words that are not
                    // zero need not share a bit: `(x | 1) & (y | 2)` is 0
                    // for `x == y == 0`, and only their bits can say more.
                    Some(true)
                } else {
                    self.nonzero(op, facts, depth - 1)
                }
            }
            Instruction::BinOp {
                op: IrBinOp::Or,
                lhs,
                rhs,
                ..
            } => {
                let a = self.truth(*lhs, facts, depth - 1);
                let b = self.truth(*rhs, facts, depth - 1);
                if a == Some(true) || b == Some(true) {
                    Some(true)
                } else if a == Some(false) && b == Some(false) {
                    Some(false)
                } else {
                    self.nonzero(op, facts, depth - 1)
                }
            }
            _ => self.nonzero(op, facts, depth - 1),
        }
    }
    /// Whether a word is zero, as far as its bits say: a bit known to be
    /// one makes it true, every bit known to be zero makes it false.
    fn nonzero(&self, op: Operand, facts: &Facts, depth: u8) -> Option<bool> {
        let ty = self.def(op)?.result_type().filter(|ty| scalar(*ty))?;
        let (zero, one) = self.known(op, ty, facts, depth);
        if one != 0 {
            Some(true)
        } else if zero == u64::MAX >> (64 - ty.size() * 8) {
            Some(false)
        } else {
            None
        }
    }
    fn facts(&self, op: Operand, truth: bool, out: &mut Facts, depth: u8) {
        if depth == 0 || out.0.len() >= 8 {
            return;
        }
        match self.def(op) {
            Some(Instruction::Copy { src, .. }) => self.facts(*src, truth, out, depth - 1),
            Some(Instruction::Cast {
                src,
                from_ty,
                to_ty,
                ..
            }) if from_ty.is_integer() && to_ty.is_integer() && self.boolean(*src).is_some() => {
                self.facts(*src, truth, out, depth - 1)
            }
            Some(Instruction::BinOp {
                op: IrBinOp::And,
                lhs,
                rhs,
                ..
            }) if truth => {
                self.facts(*lhs, true, out, depth - 1);
                self.facts(*rhs, true, out, depth - 1);
            }
            Some(Instruction::Cmp {
                op, lhs, rhs, ty, ..
            }) if scalar(*ty) => {
                let w = ty.size() * 8;
                let mask = u64::MAX >> (64 - w);
                if ((*op == IrCmpOp::Ne && truth) || (*op == IrCmpOp::Eq && !truth))
                    && const_in_ring(*rhs, w) == Some(0)
                    && let Some((base, m)) = self.with_const(*lhs, IrBinOp::And, *ty)
                    && m.is_power_of_two()
                {
                    out.0.push((base, w, 0, m));
                }
                if ((*op == IrCmpOp::Ne && truth) || (*op == IrCmpOp::Eq && !truth))
                    && const_in_ring(*rhs, w) == Some(0)
                    && self.known(*lhs, *ty, out, 8).0 & (mask ^ 1) == mask ^ 1
                {
                    out.0.push((*lhs, w, mask ^ 1, 1));
                }
                for (x, c) in [(*lhs, *rhs), (*rhs, *lhs)] {
                    if let Some(c) = const_in_ring(c, w) {
                        if (*op == IrCmpOp::Eq && truth) || (*op == IrCmpOp::Ne && !truth) {
                            out.0.push((x, w, !c & mask, c));
                            // Equality with an affine constant is invertible in
                            // this fixed-width ring; no no-wrap flag is needed.
                            if let Some((base, offset)) = self.with_const(x, IrBinOp::Add, *ty) {
                                let n = c.wrapping_sub(offset) & mask;
                                out.0.push((base, w, !n & mask, n));
                            } else if let Some((base, offset)) = self.binary(x, IrBinOp::Sub, *ty)
                                && let Some(offset) = const_in_ring(offset, w)
                            {
                                let n = c.wrapping_add(offset) & mask;
                                out.0.push((base, w, !n & mask, n));
                            }
                            if let Some((base, m)) = self.with_const(x, IrBinOp::And, *ty) {
                                // Impossible masked equalities supply no assumptions.
                                if c & !m == 0 {
                                    out.0.push((base, w, m & !c, c));
                                }
                            }
                            // A shift by a constant compared for equality
                            // fixes the bits the shift kept: `x >> n == c`
                            // the top `w - n` bits of `x`, `x << n == c` the
                            // low `w - n`. A constant the shift cannot
                            // produce (a bit where it put zeros, or for an
                            // arithmetic shift a broken run of sign copies)
                            // is an equality nothing satisfies and supplies
                            // no assumption.
                            if let Some(Instruction::BinOp {
                                op: shift @ (IrBinOp::LShr | IrBinOp::AShr | IrBinOp::Shl),
                                lhs: base,
                                rhs: count,
                                ty: t,
                                ..
                            }) = self.def(x)
                                && same_width_scalar(*t, *ty)
                                && let Some(n) = fixed_shift_count(*count, w)
                            {
                                let kept = mask >> n;
                                let sign_copies = mask ^ (kept >> 1);
                                let producible = match shift {
                                    IrBinOp::LShr => c & !kept == 0,
                                    IrBinOp::AShr => {
                                        c & sign_copies == 0 || c & sign_copies == sign_copies
                                    }
                                    _ => c & !(mask << n) == 0,
                                };
                                if producible {
                                    out.0.push(if *shift == IrBinOp::Shl {
                                        (*base, w, (!c & mask) >> n, c >> n)
                                    } else {
                                        (*base, w, (!c << n) & mask, (c << n) & mask)
                                    });
                                }
                            }
                        }
                    }
                }
                if matches!(op, IrCmpOp::Slt | IrCmpOp::Sge) && const_in_ring(*rhs, w) == Some(0) {
                    let sign = 1u64 << (w - 1);
                    let negative = (*op == IrCmpOp::Slt) == truth;
                    out.0.push((
                        *lhs,
                        w,
                        if negative { 0 } else { sign },
                        if negative { sign } else { 0 },
                    ));
                }
                // Normalize both edge polarities and operand orders. Only
                // unsigned upper bounds imply these high known-zero bits.
                let upper = match (*op, truth) {
                    (IrCmpOp::Ult, true) | (IrCmpOp::Uge, false) => Some((*lhs, *rhs, true)),
                    (IrCmpOp::Ule, true) | (IrCmpOp::Ugt, false) => Some((*lhs, *rhs, false)),
                    (IrCmpOp::Ugt, true) | (IrCmpOp::Ule, false) => Some((*rhs, *lhs, true)),
                    (IrCmpOp::Uge, true) | (IrCmpOp::Ult, false) => Some((*rhs, *lhs, false)),
                    _ => None,
                };
                if let Some((value, bound, strict)) = upper
                    && let Some(c) = const_in_ring(bound, w)
                    && let Some(max) = if strict { c.checked_sub(1) } else { Some(c) }
                {
                    let used = if max == 0 {
                        0
                    } else {
                        u64::MAX >> max.leading_zeros()
                    };
                    out.0.push((value, w, !used & mask, 0));
                }
            }
            _ => {}
        }
    }
    fn simplify_operand(&self, op: Operand, ty: IrType, facts: &Facts) -> Operand {
        // This helper substitutes conditional facts; it is not another
        // unconditional constant folder or a constant-carrier normalizer.
        if facts.0.is_empty() || matches!(op, Operand::Const(_)) {
            return op;
        }
        if let Some(n) = self.value(op, ty, facts) {
            return constant(n, ty);
        }
        if let Some(Instruction::BinOp {
            op: bin,
            lhs,
            rhs,
            ty: t,
            ..
        }) = self.def(op)
            && same_width_scalar(*t, ty)
        {
            let a = self.value(*lhs, ty, facts);
            let b = self.value(*rhs, ty, facts);
            if b == Some(0)
                && matches!(
                    bin,
                    IrBinOp::Add | IrBinOp::Sub | IrBinOp::Or | IrBinOp::Xor
                )
            {
                return *lhs;
            }
            if a == Some(0) && matches!(bin, IrBinOp::Add | IrBinOp::Or | IrBinOp::Xor) {
                return *rhs;
            }
        }
        op
    }
}
fn scalar(ty: IrType) -> bool {
    matches!(
        ty,
        IrType::I8
            | IrType::U8
            | IrType::I16
            | IrType::U16
            | IrType::I32
            | IrType::U32
            | IrType::I64
            | IrType::U64
    )
}
fn constant(n: u64, ty: IrType) -> Operand {
    Operand::Const(IrConst::from_i64(n as i64, ty))
}
/// The least and the greatest `w`-bit value with the known bits `(zero,
/// one)`, in unsigned or in two's-complement order. Every bit that is not
/// known takes the value that moves the result furthest; under a signed
/// order the top bit moves it the other way.
fn extremes((zero, one): (u64, u64), w: usize, signed: bool) -> (u64, u64) {
    let mask = u64::MAX >> (64 - w);
    let free = mask & !(zero | one);
    let top = if signed { free & (1u64 << (w - 1)) } else { 0 };
    (one | top, one | (free ^ top))
}
fn compare(op: IrCmpOp, a: u64, b: u64, w: usize) -> bool {
    let signed = |n: u64| ((n << (64 - w)) as i64) >> (64 - w);
    match op {
        IrCmpOp::Eq => a == b,
        IrCmpOp::Ne => a != b,
        IrCmpOp::Ult => a < b,
        IrCmpOp::Ule => a <= b,
        IrCmpOp::Ugt => a > b,
        IrCmpOp::Uge => a >= b,
        IrCmpOp::Slt => signed(a) < signed(b),
        IrCmpOp::Sle => signed(a) <= signed(b),
        IrCmpOp::Sgt => signed(a) > signed(b),
        IrCmpOp::Sge => signed(a) >= signed(b),
    }
}
fn bin(dest: Value, op: IrBinOp, lhs: Operand, rhs: Operand, ty: IrType) -> Instruction {
    Instruction::BinOp {
        dest,
        op,
        lhs,
        rhs,
        ty,
    }
}
fn copy(dest: Value, src: Operand) -> Vec<Instruction> {
    vec![Instruction::Copy { dest, src }]
}

fn fold_known_bitop(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
) -> Option<Vec<Instruction>> {
    if let Instruction::Cast {
        dest,
        src,
        from_ty,
        to_ty,
    } = inst
        && scalar(*from_ty)
        && scalar(*to_ty)
        && from_ty.size() < to_ty.size()
        && let Some(Instruction::Cast {
            src: orig,
            from_ty: orig_ty,
            to_ty: mid_ty,
            ..
        }) = cx.def(*src)
        && *mid_ty == *from_ty
        && same_width_scalar(*orig_ty, *to_ty)
    {
        let w = to_ty.size() * 8;
        let nw = from_ty.size() * 8;
        let mask = u64::MAX >> (64 - w);
        let nmask = u64::MAX >> (64 - nw);
        let upper = mask ^ nmask;
        let (kz, ko) = cx.known(*orig, *to_ty, facts, 8);
        let same_rep = *orig_ty == *to_ty || (kz & (1u64 << (w - 1))) != 0;
        if same_rep {
            if from_ty.is_unsigned() && (kz & upper) == upper {
                return Some(copy(*dest, *orig));
            }
            if from_ty.is_signed() {
                let sign_and_upper = upper | (1u64 << (nw - 1));
                if (kz & sign_and_upper) == sign_and_upper
                    || (ko & sign_and_upper) == sign_and_upper
                {
                    return Some(copy(*dest, *orig));
                }
            }
        }
    }
    if let Instruction::BinOp {
        dest,
        op: IrBinOp::AShr,
        lhs,
        rhs,
        ty,
    } = inst
        && scalar(*ty)
    {
        let w = ty.size() * 8;
        let (kz, _) = cx.known(*lhs, *ty, facts, 8);
        if (kz & (1u64 << (w - 1))) != 0 {
            return Some(vec![bin(*dest, IrBinOp::LShr, *lhs, *rhs, *ty)]);
        }
    }
    if facts.0.is_empty() {
        return None;
    }
    let Instruction::BinOp {
        dest,
        op: op @ (IrBinOp::And | IrBinOp::Or),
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
    let w = ty.size() * 8;
    let mask = u64::MAX >> (64 - w);
    for (other, c_op) in [(*lhs, *rhs), (*rhs, *lhs)] {
        if matches!(other, Operand::Const(_)) {
            continue;
        }
        let Some(c) = const_in_ring(c_op, w) else {
            continue;
        };
        let (kz, ko) = cx.known(other, *ty, facts, 8);
        match op {
            IrBinOp::And => {
                if c & !kz == 0 {
                    return Some(copy(*dest, constant(0, *ty)));
                }
                if (!c & mask) & !kz == 0 {
                    return Some(copy(*dest, other));
                }
            }
            IrBinOp::Or => {
                if (c & mask) & !ko == 0 {
                    return Some(copy(*dest, other));
                }
                if (!c & mask) & !ko == 0 {
                    return Some(copy(*dest, constant(mask, *ty)));
                }
            }
            _ => {}
        }
    }
    None
}

/// Keep failed optional recognizers from changing later recognizers' fuel.
/// The query is monomorphized; no function pointer, allocation or new budget.
fn query_without_spending_on_failure(
    cx: &Context<'_>,
    query: impl FnOnce() -> Option<Vec<Instruction>>,
) -> Option<Vec<Instruction>> {
    let budget = cx.visits.get();
    let replacement = query();
    if replacement.is_none() {
        cx.visits.set(budget);
    }
    replacement
}

/// Consumer-local comparison facts, separate from recognizer dispatch.
fn fold_comparison(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
    fresh: Value,
) -> Option<Vec<Instruction>> {
    let Instruction::Cmp {
        dest,
        op,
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
    let dest = *dest;
    // Decided by the facts of the edge or by the operands' own bits:
    // `(x | 1) == 0`, `(x & 7) < 8`.
    let budget = cx.visits.get();
    if let Some(b) = cx.truth(Operand::Value(dest), facts, 8) {
        return Some(copy(dest, constant(u64::from(b), IrType::I32)));
    }
    if facts.0.is_empty() {
        cx.visits.set(budget);
    }
    if matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
        let w = ty.size() * 8;
        for (value, k) in [(*lhs, *rhs), (*rhs, *lhs)] {
            let Some(k) = const_in_ring(k, w) else {
                continue;
            };
            if k <= 1
                && let Some((a, b)) = cx.binary(value, IrBinOp::And, *ty)
            {
                for (x, neg) in [(a, b), (b, a)] {
                    let is_neg = matches!(cx.def(neg),Some(Instruction::UnaryOp{op:IrUnaryOp::Neg,src,ty:t,..}) if *src==x&&*t==*ty)
                        || matches!(cx.def(neg),Some(Instruction::BinOp{op:IrBinOp::Sub,lhs:a,rhs:b,ty:t,..}) if *b==x&&*t==*ty&&const_in_ring(*a,w)==Some(0));
                    if is_neg {
                        if k == 0 {
                            return Some(vec![Instruction::Cmp {
                                dest,
                                op: *op,
                                lhs: x,
                                rhs: constant(0, *ty),
                                ty: *ty,
                            }]);
                        }
                        return Some(vec![
                            bin(fresh, IrBinOp::And, x, constant(1, *ty), *ty),
                            Instruction::Cmp {
                                dest,
                                op: *op,
                                lhs: Operand::Value(fresh),
                                rhs: constant(1, *ty),
                                ty: *ty,
                            },
                        ]);
                    }
                }
            }
            if k == 0
                && let Some((a, b)) = cx.binary(value, IrBinOp::Or, *ty)
            {
                for (x, boolean) in [(a, b), (b, a)] {
                    if let Some(Instruction::Cmp {
                        op: p,
                        lhs: u,
                        rhs: v,
                        ty: t,
                        ..
                    }) = cx.boolean(boolean).and_then(|b| cx.def(b))
                        && t.size() == ty.size()
                        && matches!(p, IrCmpOp::Ne | IrCmpOp::Ugt)
                        && ((*u == x && const_in_ring(*v, w) == Some(0))
                            || (*p == IrCmpOp::Ne && *v == x && const_in_ring(*u, w) == Some(0)))
                    {
                        return Some(vec![Instruction::Cmp {
                            dest,
                            op: *op,
                            lhs: x,
                            rhs: constant(0, *ty),
                            ty: *ty,
                        }]);
                    }
                }
            }
        }
    }
    None
}

fn fold(
    inst: &Instruction,
    cx: &Context<'_>,
    facts: &Facts,
    fresh: Value,
) -> Option<Vec<Instruction>> {
    cx.visits.set(512);
    // A select whose condition is decided is the arm it chooses:
    // `y ? __builtin_ctz(y) : 32` for `y = x | 1`.
    if let Instruction::Select {
        dest,
        cond,
        true_val,
        false_val,
        ..
    } = inst
        && let Some(chosen) = cx.truth(*cond, facts, 8)
    {
        return Some(copy(*dest, if chosen { *true_val } else { *false_val }));
    }
    // The questions this function asks first leave the recognizers behind
    // them the budget they had.
    cx.visits.set(512);
    if let Some(replacement) = count_observe::fold_with_facts(inst, cx, facts) {
        return Some(replacement);
    }
    if let Some(replacement) =
        query_without_spending_on_failure(cx, || count_observe::exact(inst, cx, facts))
    {
        return Some(replacement);
    }
    if let Some(replacement) = extrema::fold(inst, cx) {
        return Some(replacement);
    }
    if let Some(replacement) = reverse_networks::fold(inst, cx, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = count_merge::fold(inst, cx, facts, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = count_width::fold(inst, cx, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = guards::fold(inst, cx, facts, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = complements::fold(inst, cx, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = identities::fold(inst, cx, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = shift_observe::fold(inst, cx) {
        return Some(replacement);
    }
    if let Some(replacement) =
        query_without_spending_on_failure(cx, || shift_algebra::fold(inst, cx))
    {
        return Some(replacement);
    }
    if let Some(replacement) =
        query_without_spending_on_failure(cx, || quotient_observe::fold(inst, cx, facts, fresh))
    {
        return Some(replacement);
    }
    if let Some(replacement) = relational_guards::fold(inst, cx) {
        return Some(replacement);
    }
    if let Some(replacement) = select_facts::fold(inst, cx, facts, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = logic::fold(inst, cx, fresh) {
        return Some(replacement);
    }
    if let Some(replacement) = fold_known_bitop(inst, cx, facts) {
        return Some(replacement);
    }
    let dest = inst.dest()?;
    if let Instruction::Select {
        cond,
        true_val,
        false_val,
        ..
    } = inst
        && boolean_tree(*true_val, cx, 8)
        && boolean_tree(*false_val, cx, 8)
    {
        let mut local = Facts(facts.0.clone());
        cx.facts(*cond, true, &mut local, 8);
        let a = cx.truth(*true_val, &local, 8);
        let b = cx.truth(*false_val, &local, 8);
        if a.is_some() && a == b {
            return Some(copy(dest, *false_val));
        }
    }
    // The non-Boolean case is specifically a nested constant-choice
    // observation, not a general select-DAG simplifier. In particular, leave
    // count-idiom accumulator networks intact for the existing recognizer.
    let constant_choice = |op| {
        matches!(
            cx.def(op),
            Some(Instruction::Select {
                true_val: Operand::Const(_),
                false_val: Operand::Const(_),
                ..
            })
        )
    };
    if let Instruction::Select {
        cond,
        true_val,
        false_val,
        ty,
        ..
    } = inst
        && scalar(*ty)
        && ((constant_choice(*true_val) && matches!(false_val, Operand::Const(_)))
            || (constant_choice(*false_val) && matches!(true_val, Operand::Const(_))))
    {
        let mut yes_facts = Facts(facts.0.clone());
        let mut no_facts = Facts(facts.0.clone());
        cx.facts(*cond, true, &mut yes_facts, 8);
        cx.facts(*cond, false, &mut no_facts, 8);
        let yes = cx.simplify_operand(*true_val, *ty, &yes_facts);
        let no = cx.simplify_operand(*false_val, *ty, &no_facts);
        if yes != *true_val || no != *false_val {
            if const_in_ring(yes, ty.size() * 8) == Some(1)
                && const_in_ring(no, ty.size() * 8) == Some(0)
                && boolean_tree(*cond, cx, 8)
            {
                return Some(copy(dest, *cond));
            }
            return Some(vec![Instruction::Select {
                dest,
                cond: *cond,
                true_val: yes,
                false_val: no,
                ty: *ty,
            }]);
        }
    }
    if let Instruction::BinOp {
        op: IrBinOp::And,
        lhs,
        rhs,
        ty,
        ..
    } = inst
    {
        // Boolean implication/substitution; neither operand may be an arbitrary
        // integer whose nonzero value differs from canonical true.
        for (guard, other) in [(*lhs, *rhs), (*rhs, *lhs)] {
            if !boolean_tree(guard, cx, 8) || !boolean_tree(other, cx, 8) {
                continue;
            }
            let mut local = Facts(facts.0.clone());
            cx.facts(guard, true, &mut local, 8);
            match cx.truth(other, &local, 8) {
                Some(true) => return Some(copy(dest, guard)),
                Some(false) => return Some(copy(dest, constant(0, *ty))),
                None => {}
            }
            if let Some(Instruction::Cmp {
                op,
                lhs: a,
                rhs: b,
                ty: t,
                ..
            }) = cx.def(other)
                && scalar(*t)
            {
                let x = cx.simplify_operand(*a, *t, &local);
                let y = cx.simplify_operand(*b, *t, &local);
                if x != *a || y != *b {
                    return Some(vec![
                        Instruction::Cmp {
                            dest: fresh,
                            op: *op,
                            lhs: x,
                            rhs: y,
                            ty: *t,
                        },
                        bin(dest, IrBinOp::And, guard, Operand::Value(fresh), *ty),
                    ]);
                }
            }
            // Exact small unsigned modular range, not a signed-range guess.
            if let Some(Instruction::Cmp {
                op: IrCmpOp::Ult,
                lhs: a,
                rhs: b,
                ty: t,
                ..
            }) = cx.def(guard)
                && scalar(*t)
                && let Some(count) = const_in_ring(*b, t.size() * 8)
                && (1..=16).contains(&count)
                && let Some((x, offset)) = cx.with_const(*a, IrBinOp::Add, *t)
            {
                let w = t.size() * 8;
                let mask = u64::MAX >> (64 - w);
                let mut hits = Vec::new();
                let mut known = true;
                for i in 0..count {
                    let n = i.wrapping_sub(offset) & mask;
                    let mut f = Facts(facts.0.clone());
                    f.0.push((x, w, !n & mask, n));
                    match cx.truth(other, &f, 8) {
                        Some(true) => hits.push(n),
                        Some(false) => {}
                        None => {
                            known = false;
                            break;
                        }
                    }
                }
                if known && hits.len() == 1 {
                    return Some(vec![Instruction::Cmp {
                        dest,
                        op: IrCmpOp::Eq,
                        lhs: x,
                        rhs: constant(hits[0], *t),
                        ty: *t,
                    }]);
                }
            }
        }
    }
    if matches!(inst, Instruction::Cmp { .. }) {
        fold_comparison(inst, cx, facts, fresh)
    } else {
        arithmetic(inst, cx, fresh)
    }
}
fn boolean_tree(op: Operand, cx: &Context<'_>, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    if cx.boolean(op).is_some() {
        return true;
    }
    match cx.def(op) {
        Some(Instruction::BinOp {
            op: IrBinOp::And | IrBinOp::Or,
            lhs,
            rhs,
            ..
        }) => boolean_tree(*lhs, cx, depth - 1) && boolean_tree(*rhs, cx, depth - 1),
        _ => matches!(op,Operand::Const(c) if matches!(c.to_i128(),Some(0|1))),
    }
}

fn scale(op: Operand, ty: IrType, cx: &Context<'_>) -> Option<(Operand, u64)> {
    // Earlier canonicalization spells multiplication by two as x+x.
    if let Some((a, b)) = cx.binary(op, IrBinOp::Add, ty)
        && a == b
    {
        return Some((a, 2));
    }
    if let Some(x) = cx.with_const(op, IrBinOp::Mul, ty) {
        return Some(x);
    }
    let (x, s) = cx.binary(op, IrBinOp::Shl, ty)?;
    let s = const_in_ring(s, ty.size() * 8)?;
    (s < ty.size() as u64 * 8).then(|| (x, 1u64 << s))
}
fn division(op: Operand, ty: IrType, cx: &Context<'_>) -> Option<(Operand, u64)> {
    if let Some((x, d)) = cx.binary(op, IrBinOp::UDiv, ty) {
        return Some((x, const_in_ring(d, ty.size() * 8)?));
    }
    let (x, s) = cx.binary(op, IrBinOp::LShr, ty)?;
    let s = const_in_ring(s, ty.size() * 8)?;
    (s < ty.size() as u64 * 8).then(|| (x, 1u64 << s))
}
fn remainder(op: Operand, ty: IrType, cx: &Context<'_>) -> Option<(Operand, u64)> {
    if let Some((x, d)) = cx.binary(op, IrBinOp::URem, ty) {
        return Some((x, const_in_ring(d, ty.size() * 8)?));
    }
    let (x, m) = cx.with_const(op, IrBinOp::And, ty)?;
    let d = m.checked_add(1)?;
    d.is_power_of_two().then_some((x, d))
}
fn arithmetic(inst: &Instruction, cx: &Context<'_>, fresh: Value) -> Option<Vec<Instruction>> {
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
    if !matches!(ty, IrType::U32 | IrType::U64) {
        return None;
    }
    let w = ty.size() * 8;
    let ring = u64::MAX >> (64 - w);
    if *op == IrBinOp::And {
        for (value, m) in [(*lhs, *rhs), (*rhs, *lhs)] {
            let Some(m) = const_in_ring(m, w) else {
                continue;
            };
            if m == 0 || m == ring || !(m + 1).is_power_of_two() {
                continue;
            }
            let Some((shifted, b)) = cx.with_const(value, IrBinOp::Add, *ty) else {
                continue;
            };
            let Some((added, s)) = cx.binary(shifted, IrBinOp::LShr, *ty) else {
                continue;
            };
            let Some(s) = const_in_ring(s, w) else {
                continue;
            };
            if s == 0 || s >= w as u64 || m > (ring >> s) {
                continue;
            }
            let Some((x, a)) = cx.with_const(added, IrBinOp::Add, *ty) else {
                continue;
            };
            if a & ((1u64 << s) - 1) == 0 && ((a >> s).wrapping_add(b) & m) == 0 {
                return Some(vec![
                    bin(fresh, IrBinOp::LShr, x, constant(s, *ty), *ty),
                    bin(
                        *dest,
                        IrBinOp::And,
                        Operand::Value(fresh),
                        constant(m, *ty),
                        *ty,
                    ),
                ]);
            }
        }
    }
    if *op != IrBinOp::Add {
        return None;
    }
    for (qa, ra) in [(*lhs, *rhs), (*rhs, *lhs)] {
        let Some((q, qs)) = scale(qa, *ty, cx) else {
            continue;
        };
        let Some((x, d)) = division(q, *ty, cx) else {
            continue;
        };
        if d == 0 {
            continue;
        }
        let (rterm, mask) = cx
            .with_const(ra, IrBinOp::And, *ty)
            .map_or((ra, None), |(v, m)| (v, Some(m)));
        let Some((r, s)) = scale(rterm, *ty, cx) else {
            continue;
        };
        let Some((y, rd)) = remainder(r, *ty, cx) else {
            continue;
        };
        if x != y || d != rd || s == 0 || d.wrapping_mul(s) & ring != qs {
            continue;
        }
        let one_use =
            |v: Operand| matches!(v,Operand::Value(v) if cx.uses.get(v.0 as usize)==Some(&1));
        if !one_use(qa) && !one_use(ra) {
            continue;
        }
        let product = bin(*dest, IrBinOp::Mul, x, constant(s, *ty), *ty);
        let Some(m) = mask else {
            return Some(vec![product]);
        };
        if m == 0 {
            continue;
        }
        let k = m.trailing_zeros();
        let high = ring & (u64::MAX << k);
        let max = (d as u128 - 1) * s as u128;
        if max > ring as u128 || qs.trailing_zeros() < k {
            continue;
        }
        let used = if max == 0 {
            0
        } else {
            u64::MAX >> (max as u64).leading_zeros()
        };
        if (m ^ high) & used != 0 {
            continue;
        }
        return Some(vec![
            bin(fresh, IrBinOp::Mul, x, constant(s, *ty), *ty),
            bin(
                *dest,
                IrBinOp::And,
                Operand::Value(fresh),
                constant(high, *ty),
                *ty,
            ),
        ]);
    }
    None
}

// A previous recognizer can leave its now-dead input network in place until
// DCE. Do not synthesize those dead trees (or cycles) merely to change code
// which will be discarded. This is a selection filter, not a deletion pass.
fn live_values(func: &IrFunction, defs: &[Option<Instruction>]) -> Vec<bool> {
    fn reads(inst: &Instruction, pending: &mut Vec<Value>) {
        crate::backend::liveness::for_each_operand_in_instruction(inst, |op| {
            if let Operand::Value(v) = op {
                pending.push(*v);
            }
        });
        crate::backend::liveness::for_each_value_use_in_instruction(inst, |v| pending.push(*v));
    }
    let mut live = vec![false; defs.len()];
    let mut pending = Vec::new();
    for block in &func.blocks {
        for inst in &block.instructions {
            if inst.dest().is_none() || crate::passes::dce::has_side_effects(inst) {
                reads(inst, &mut pending);
                if let Some(dest) = inst.dest() {
                    pending.push(dest);
                }
            }
        }
        crate::backend::liveness::for_each_operand_in_terminator(&block.terminator, |op| {
            if let Operand::Value(v) = op {
                pending.push(*v);
            }
        });
    }
    while let Some(value) = pending.pop() {
        let Some(marked) = live.get_mut(value.0 as usize) else {
            continue;
        };
        if *marked {
            continue;
        }
        *marked = true;
        if let Some(Some(inst)) = defs.get(value.0 as usize) {
            reads(inst, &mut pending);
        }
    }
    live
}

/// The single authority for the `CCC_NO_BOOL_ALGEBRA` kill switch.
///
/// This used to be read in two places, and the two spellings did not mean the
/// same thing: `recognize_function` asked for the value as UTF-8, which fails
/// for a value that is not valid UTF-8, while the fact pass asked for it as an
/// `OsString`, which succeeds for any present value. A non-UTF-8 assignment
/// therefore switched the boolean algebra off in one path and left it on in
/// the other -- the same knob, two answers, inside one pipeline. Presence is
/// the intended contract ("is it set"), matching every other `CCC_NO_*` gate,
/// so the `OsString` spelling is the one kept.
///
/// It is also cached for the process lifetime, following `dce_debug_enabled`:
/// re-reading the environment per function is a self-host compile-time tax
/// (lock + hash lookup + `OsString` alloc) for a value that cannot change.
pub(super) fn bool_algebra_disabled() -> bool {
    static FLAG: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_BOOL_ALGEBRA").is_some());
    *FLAG
}

/// The single authority for the `CCC_NO_LOWEST_SET_BIT` kill switch.
///
/// Same contract as [`bool_algebra_disabled`]: presence of the variable is the
/// answer, not its text, and the answer is cached for the process lifetime.
/// The gate exists so the differential batteries can A/B the `1 << Ctz(y)`
/// rewrite (A/B: `A = set`, `B = unset`) without a second binary, and so a
/// miscompile can be bisected to this one rule in a single run.
pub(super) fn lowest_set_bit_disabled() -> bool {
    static FLAG: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_LOWEST_SET_BIT").is_some());
    *FLAG
}

/// The single authority for the `CCC_NO_COMPARE_DOMINANCE` kill switch.
///
/// Same contract as [`lowest_set_bit_disabled`]: presence of the variable is
/// the answer, not its text, and the answer is cached for the process lifetime.
/// The gate exists so the differential batteries can A/B the two-comparison
/// dominance rewrite (`(x != 0) & (x > 4)` -> `x > 4`) without a second binary,
/// and so a miscompile can be bisected to this one rule in a single run.
pub(super) fn compare_dominance_disabled() -> bool {
    static FLAG: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_COMPARE_DOMINANCE").is_some());
    *FLAG
}

/// The single authority for the `CCC_NO_BIT_SELECT` kill switch.
///
/// Same contract as [`compare_dominance_disabled`]: presence of the variable is
/// the answer, not its text, and the answer is cached for the process lifetime.
/// The gate exists so the differential batteries can A/B the single-bit
/// selection rewrite (`x | 1 << n` -> `BitSet`, `x & ~(1 << n)` -> `BitClear`,
/// `x ^ 1 << n` -> `BitToggle`, `(x & 1 << n) != 0` -> `BitTest`) without a
/// second binary, and so a miscompile can be bisected to those four rules in a
/// single run.
/// Predicate-materialization kill switch (`c ? 1 : 0` -> `c != 0`).
///
/// Unset by default; `CCC_NO_PREDICATE_MATERIALIZE=1` restores the select
/// lowering for A/B measurement and bisection.
pub(super) fn predicate_disabled() -> bool {
    static FLAG: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_PREDICATE_MATERIALIZE").is_some());
    *FLAG
}

pub(super) fn bit_select_disabled() -> bool {
    static FLAG: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_BIT_SELECT").is_some());
    *FLAG
}

/// The single authority for the `CCC_NO_DIFF_BRANCH` kill switch.
///
/// Same contract as [`compare_dominance_disabled`]: presence of the variable
/// is the answer, not its text, and the answer is cached for the process
/// lifetime. The gate exists so the differential batteries can A/B the
/// difference-branch rewrite (`if (a ^ b)` / `if (a - b)` -> `if (a != b)`)
/// without a second binary, and so a miscompile can be bisected to this one
/// rule in a single run.
pub(super) fn diff_branch_disabled() -> bool {
    static FLAG: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("CCC_NO_DIFF_BRANCH").is_some());
    *FLAG
}

/// Synthesize BMI2 `Bzhi(x, count)` for `x & ((1 << count) - 1)` and
/// `x & ~(-1 << count)` when `(count & 0xFF)` is provably `< width` (so
/// `BZHI`'s 8-bit saturating index agrees bit-for-bit with the shift mask).
fn fold_bzhi_mask(inst: &Instruction, cx: &Context<'_>, facts: &Facts) -> Option<Vec<Instruction>> {
    let Instruction::BinOp {
        dest,
        op: IrBinOp::And,
        lhs,
        rhs,
        ty,
    } = inst
    else {
        return None;
    };
    if !matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64) {
        return None;
    }
    let w = ty.size() * 8;
    for (x, raw_mask_op) in [(*lhs, *rhs), (*rhs, *lhs)] {
        let Operand::Value(raw_mv) = raw_mask_op else {
            continue;
        };
        if cx.uses.get(raw_mv.0 as usize) != Some(&1) {
            continue;
        }
        // Peel an optional zero-extending U32 -> 64-bit Cast on the mask.
        let (mask_op, mw) = match cx.def(raw_mask_op) {
            Some(Instruction::Cast {
                src: Operand::Value(inner_v),
                from_ty: IrType::U32,
                to_ty,
                ..
            }) if w == 64
                && same_width_scalar(*to_ty, *ty)
                && cx.uses.get(inner_v.0 as usize) == Some(&1) =>
            {
                (Operand::Value(*inner_v), 32usize)
            }
            _ => (raw_mask_op, w),
        };
        let ring = u64::MAX >> (64 - mw);
        cx.visits.set(256);
        let (raw_shl_op, want_base) = match cx.def(mask_op) {
            Some(Instruction::BinOp {
                op: IrBinOp::Sub,
                lhs: s,
                rhs: one,
                ty: mty,
                ..
            }) if mty.is_integer()
                && mty.size() * 8 == mw
                && const_in_ring(*one, mw) == Some(1) =>
            {
                (*s, 1u64)
            }
            Some(Instruction::BinOp {
                op: IrBinOp::Add,
                lhs: a,
                rhs: b,
                ty: mty,
                ..
            }) if mty.is_integer() && mty.size() * 8 == mw => {
                if const_in_ring(*b, mw) == Some(ring) {
                    (*a, 1u64)
                } else if const_in_ring(*a, mw) == Some(ring) {
                    (*b, 1u64)
                } else {
                    continue;
                }
            }
            Some(Instruction::UnaryOp {
                op: IrUnaryOp::Not,
                src: s,
                ty: mty,
                ..
            }) if mty.is_integer() && mty.size() * 8 == mw => (*s, ring),
            Some(Instruction::BinOp {
                op: IrBinOp::Xor,
                lhs: a,
                rhs: b,
                ty: mty,
                ..
            }) if mty.is_integer() && mty.size() * 8 == mw => {
                // `mask = a ^ ring` is `~a`, so the BZHI shape is
                // `~(-1 << count) == (1 << count) - 1` and the shifted base is
                // the all-ones `ring`.  `(1 << count) ^ ring` is `~(1 << count)`
                // -- "clear one bit", NOT a low-bits mask -- and must never
                // reach the BZHI rewrite.
                if const_in_ring(*b, mw) == Some(ring) {
                    (*a, ring)
                } else if const_in_ring(*a, mw) == Some(ring) {
                    (*b, ring)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        let Operand::Value(raw_sv) = raw_shl_op else {
            continue;
        };
        if cx.uses.get(raw_sv.0 as usize) != Some(&1) {
            continue;
        }
        // Peel an optional U32/I32 -> 64-bit Cast on `1 << count` when `want_base == 1`
        // (`(uint64_t)(1u << count) - 1`, valid for `count < 32`, or `< 31` if signed).
        let (shl_op, sw, signed_shl_ext) = match cx.def(raw_shl_op) {
            Some(Instruction::Cast {
                src: Operand::Value(inner_sv),
                from_ty: from_s @ (IrType::U32 | IrType::I32),
                to_ty,
                ..
            }) if mw == 64
                && want_base == 1
                && to_ty.is_integer()
                && to_ty.size() * 8 == 64
                && cx.uses.get(inner_sv.0 as usize) == Some(&1) =>
            {
                (Operand::Value(*inner_sv), 32usize, from_s.is_signed())
            }
            _ => (raw_shl_op, mw, false),
        };
        let Some(Instruction::BinOp {
            op: IrBinOp::Shl,
            lhs: base,
            rhs: count,
            ty: sty,
            ..
        }) = cx.def(shl_op)
        else {
            continue;
        };
        if !sty.is_integer()
            || sty.size() * 8 != sw
            || const_in_ring(*base, sw) != Some(want_base)
            || !matches!(count, Operand::Value(_))
        {
            continue;
        }
        let count_ty = cx.def(*count).and_then(|d| d.result_type()).unwrap_or(*ty);
        if !scalar(count_ty) {
            continue;
        }
        // BZHI reads its index modulo 256, so the count must be provably
        // below the mask width. A sign-extended `1 << count` needs the
        // stricter `count < 31`: at `count == 31` the 32-bit shift result is
        // negative and its 64-bit sign extension is not a low-bits mask. That
        // is `(kz & 0xE0) == 0xE0` (below 32) plus at least one of bits 0..=4
        // known zero (not 31), which admits every `count & 30`-style index the
        // old `count < 16` bound refused.
        let (kz, _) = cx.known(*count, count_ty, facts, 8);
        let count_in_range = if signed_shl_ext {
            (kz & 0xE0) == 0xE0 && (kz & 0x1F) != 0
        } else if sw == 64 {
            (kz & 0xC0) == 0xC0
        } else {
            (kz & 0xE0) == 0xE0
        };
        if count_in_range {
            return Some(vec![bin(*dest, IrBinOp::Bzhi, x, *count, *ty)]);
        }
    }
    None
}

pub(super) fn run(func: &mut IrFunction) -> usize {
    run_with_bmi2(func, false)
}

pub(super) fn run_with_bmi2(func: &mut IrFunction, has_bmi2: bool) -> usize {
    use crate::ir::reexports::Terminator;
    let has_bmi2 = has_bmi2
        && !func
            .target_features
            .iter()
            .any(|f| matches!(f.as_str(), "-bmi2" | "no-bmi2"));
    if func
        .blocks
        .iter()
        .any(|b| !b.source_spans.is_empty() && b.source_spans.len() != b.instructions.len())
    {
        return 0;
    }
    // max_value_id includes the next-ID watermark. Bound the dense snapshot
    // BEFORE allocating: exhausted/sparse IDs must lose this optimization,
    // not attempt a terabyte allocation while checking for ID exhaustion.
    let max_id = func.max_value_id();
    if func.next_value_id == u32::MAX || max_id > 1_000_000 {
        return 0;
    }
    let mut defs = vec![None; max_id as usize + 1];
    let mut uses = vec![0u32; defs.len()];
    for b in &func.blocks {
        for i in &b.instructions {
            if let Some(d) = i.dest() {
                if defs[d.0 as usize].is_some() {
                    return 0;
                }
                defs[d.0 as usize] = Some(i.clone());
            }
            crate::backend::liveness::for_each_operand_in_instruction(i, |o| {
                if let Operand::Value(v) = o {
                    uses[v.0 as usize] = uses[v.0 as usize].saturating_add(1)
                }
            });
            crate::backend::liveness::for_each_value_use_in_instruction(i, |v| {
                uses[v.0 as usize] = uses[v.0 as usize].saturating_add(1);
            });
        }
        crate::backend::liveness::for_each_operand_in_terminator(&b.terminator, |o| {
            if let Operand::Value(v) = o {
                uses[v.0 as usize] = uses[v.0 as usize].saturating_add(1)
            }
        });
    }
    let live = live_values(func, &defs);
    let cx = Context {
        defs: &defs,
        uses: &uses,
        visits: std::cell::Cell::new(512),
        disable_logic: bool_algebra_disabled(),
        wrap_signed_overflow: func.pass_policy.wrap_signed_overflow,
    };
    let mut next = func
        .next_value_id
        .max(func.max_value_id().saturating_add(1));
    let mut plans = Vec::new();
    let mut terminal_plans = Vec::new();
    let labels = crate::ir::analysis::build_label_map(func);
    if labels.len() != func.blocks.len() {
        return 0;
    }
    let (preds, _) = crate::ir::analysis::build_cfg(func, &labels);
    for (bi, b) in func.blocks.iter().enumerate() {
        cx.visits.set(512);
        let mut facts = Facts(vec![]);
        // A unique incoming edge is a dominance certificate for its condition.
        // Do not assume a fact merely because one of several predecessors has it.
        if bi != 0 && preds.len(bi) == 1 {
            let pred = &func.blocks[preds.row(bi)[0] as usize];
            if let Terminator::CondBranch {
                cond,
                true_label,
                false_label,
            } = &pred.terminator
                && true_label != false_label
            {
                cx.facts(*cond, *true_label == b.label, &mut facts, 8);
            }
        }
        for (ii, i) in b.instructions.iter().enumerate() {
            if i.dest().is_some_and(|dest| !live[dest.0 as usize]) {
                continue;
            }
            let Some(after) = next.checked_add(1) else {
                return 0;
            };
            let candidate = fold(i, &cx, &facts, Value(next))
                .or_else(|| has_bmi2.then(|| fold_bzhi_mask(i, &cx, &facts)).flatten());
            if let Some(replacement) = candidate {
                // All but the final root definition are fresh temporaries.
                // Boolean recipes can introduce two, not merely one.
                let Ok(temporaries) = u32::try_from(replacement.len().saturating_sub(1)) else {
                    return 0;
                };
                next = if temporaries == 0 {
                    next
                } else {
                    let Some(end) = after.checked_add(temporaries - 1) else {
                        return 0;
                    };
                    end
                };
                plans.push((bi, ii, replacement));
            }
        }
        if !facts.0.is_empty()
            && let Terminator::CondBranch {
                cond,
                true_label,
                false_label,
            } = &b.terminator
            && true_label != false_label
        {
            cx.visits.set(512);
            if let Some(truth) = count_observe::branch(*cond, &cx, &facts, 8) {
                terminal_plans.push((bi, truth));
            }
        }
    }
    let changes = plans.len() + terminal_plans.len();
    for (bi, truth) in terminal_plans {
        if let Terminator::CondBranch { cond, .. } = &mut func.blocks[bi].terminator {
            *cond = constant(u64::from(truth), IrType::I32);
        }
    }
    for (bi, ii, replacement) in plans.into_iter().rev() {
        let b = &mut func.blocks[bi];
        b.splice_inst(ii, replacement);
    }
    func.next_value_id = next;
    changes + guards::cfg(func)
}

#[cfg(test)]
#[path = "bit_idioms_facts_tests.rs"]
mod tests;

#[path = "bit_idioms_guards.rs"]
mod guards;

#[path = "bit_idioms_count_merge.rs"]
mod count_merge;

#[path = "bit_idioms_count_width.rs"]
mod count_width;

#[path = "bit_idioms_logic.rs"]
mod logic;

#[path = "bit_idioms_complements.rs"]
mod complements;

#[path = "bit_idioms_identities.rs"]
mod identities;

#[path = "bit_idioms_shift_observe.rs"]
mod shift_observe;

#[path = "bit_idioms_shift_algebra.rs"]
mod shift_algebra;

#[path = "bit_idioms_quotient_observe.rs"]
mod quotient_observe;

#[path = "bit_idioms_select_facts.rs"]
mod select_facts;

#[path = "bit_idioms_relational_guards.rs"]
mod relational_guards;

#[path = "bit_idioms_reverse_networks.rs"]
mod reverse_networks;

#[path = "bit_idioms_extrema.rs"]
mod extrema;

#[path = "bit_idioms_count_observe.rs"]
mod count_observe;
