//! Bounded integer-domain proofs for source diagnostics, not optimization.
//!
//! C's usual arithmetic conversions may map negative source values to the
//! upper half of an unsigned comparison domain. Comparing the source values
//! directly with the spelled constants is unsound. Each converted predicate
//! is piecewise constant at its endpoint and at that unsigned wrap boundary.
use crate::frontend::parser::ast::BinOp;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Relation {
    Equal,
    Complementary,
    Disjoint,
    Exhaustive,
}

#[derive(Clone, Copy)]
pub(super) struct IntegerComparison {
    op: BinOp,
    value: i128,
    unsigned_mask: Option<i128>,
}

impl IntegerComparison {
    /// Unlike BinOp::is_comparison (which also classifies &&/|| as boolean
    /// producers), only the six scalar comparisons have an integer endpoint.
    pub(super) fn accepts(op: BinOp) -> bool {
        matches!(
            op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        )
    }

    /// `bits` and `unsigned` describe the common type AFTER integer promotions
    /// and usual arithmetic conversions, not the declared operand type.
    pub(super) fn new(op: BinOp, value: i128, bits: u32, unsigned: bool) -> Option<Self> {
        // Standard integer types up to 64 bits fit. Do not truncate a 128-bit
        // domain or silently turn a signed shift into a negative modulus.
        if !Self::accepts(op) || bits == 0 || bits >= 127 {
            return None;
        }
        let unsigned_mask = unsigned.then(|| (1_i128 << bits) - 1);
        let value = if let Some(mask) = unsigned_mask {
            value & mask
        } else {
            let sign = 1_i128 << (bits - 1);
            if value < -sign || value >= sign {
                return None;
            }
            value
        };
        Some(Self {
            op,
            value,
            unsigned_mask,
        })
    }

    fn test(self, source: i128) -> bool {
        let value = self.unsigned_mask.map_or(source, |mask| source & mask);
        match self.op {
            BinOp::Eq => value == self.value,
            BinOp::Ne => value != self.value,
            BinOp::Lt => value < self.value,
            BinOp::Le => value <= self.value,
            BinOp::Gt => value > self.value,
            BinOp::Ge => value >= self.value,
            _ => false, // `new` rejects non-comparisons.
        }
    }
}

/// Prove a relation over the complete source domain. The caller establishes
/// that each comparison's common type is at least as wide as the source type,
/// so conversion can wrap only once, at zero. No sort, heap allocation or
/// iteration proportional to the integer range is needed: at most 16 probes.
/// Constant individual predicates are deliberately left to -Wtype-limits.
pub(super) fn relation(
    (lo, hi): (i128, i128),
    a: IntegerComparison,
    b: IntegerComparison,
) -> Option<Relation> {
    let mut points = [lo; 16];
    points[1] = hi;
    let mut count = 2;
    if lo < 0 && hi >= 0 && (a.unsigned_mask.is_some() || b.unsigned_mask.is_some()) {
        points[count] = -1;
        points[count + 1] = 0;
        count += 2;
    }
    for comparison in [a, b] {
        let endpoints = [
            Some(comparison.value),
            comparison
                .unsigned_mask
                .map(|mask| comparison.value - (mask + 1)),
        ];
        for endpoint in endpoints.into_iter().flatten() {
            for point in [
                endpoint.checked_sub(1),
                Some(endpoint),
                endpoint.checked_add(1),
            ]
            .into_iter()
            .flatten()
            {
                if (lo..=hi).contains(&point) {
                    points[count] = point;
                    count += 1;
                }
            }
        }
    }
    let (mut left, mut right) = (0_u32, 0_u32);
    for (index, &point) in points[..count].iter().enumerate() {
        left |= u32::from(a.test(point)) << index;
        right |= u32::from(b.test(point)) << index;
    }
    let all = (1_u32 << count) - 1;
    if left == 0 || left == all || right == 0 || right == all {
        None
    } else if left == right {
        Some(Relation::Equal)
    } else if left ^ right == all {
        Some(Relation::Complementary)
    } else if left & right == 0 {
        Some(Relation::Disjoint)
    } else if left | right == all {
        Some(Relation::Exhaustive)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPS: [BinOp; 6] = [
        BinOp::Eq,
        BinOp::Ne,
        BinOp::Lt,
        BinOp::Le,
        BinOp::Gt,
        BinOp::Ge,
    ];

    // Independent exhaustive model uses arithmetic modulo, rather than the
    // implementation's masks/endpoints. Small domains cover every value and
    // every pair of the six comparison operators, with unequal common types.
    fn reference(
        (lo, hi): (i128, i128),
        a: (BinOp, i128, u32, bool),
        b: (BinOp, i128, u32, bool),
    ) -> Option<Relation> {
        let predicate = |x: i128, (op, n, bits, unsigned): (BinOp, i128, u32, bool)| {
            let (x, n) = if unsigned {
                (x.rem_euclid(1_i128 << bits), n.rem_euclid(1_i128 << bits))
            } else {
                (x, n)
            };
            match op {
                BinOp::Eq => x == n,
                BinOp::Ne => x != n,
                BinOp::Lt => x < n,
                BinOp::Le => x <= n,
                BinOp::Gt => x > n,
                BinOp::Ge => x >= n,
                _ => unreachable!(),
            }
        };
        let left: Vec<_> = (lo..=hi).map(|x| predicate(x, a)).collect();
        let right: Vec<_> = (lo..=hi).map(|x| predicate(x, b)).collect();
        if left.iter().all(|v| *v == left[0]) || right.iter().all(|v| *v == right[0]) {
            None
        } else if left == right {
            Some(Relation::Equal)
        } else if left.iter().zip(&right).all(|(a, b)| a != b) {
            Some(Relation::Complementary)
        } else if left.iter().zip(&right).all(|(a, b)| !(*a && *b)) {
            Some(Relation::Disjoint)
        } else if left.iter().zip(&right).all(|(a, b)| *a || *b) {
            Some(Relation::Exhaustive)
        } else {
            None
        }
    }

    #[test]
    fn every_small_domain_value_agrees_with_exhaustive_converted_comparisons() {
        let mut cases = 0;
        for bits in 2..=4 {
            let sign = 1_i128 << (bits - 1);
            for domain in [(-sign, sign - 1), (0, 2 * sign - 1), (0, 1)] {
                let mut predicates = Vec::new();
                for op in OPS {
                    for width in bits..=bits + 1 {
                        for unsigned in [false, true] {
                            // A signed common type must represent the source
                            // domain; usual arithmetic conversions guarantee it.
                            if !unsigned && domain.1 >= 1_i128 << (width - 1) {
                                continue;
                            }
                            let max = (1_i128 << (width - u32::from(!unsigned))) - 1;
                            for value in [-1, 0, 1, max - 1, max] {
                                predicates.push((op, value, width, unsigned));
                            }
                        }
                    }
                }
                for &a in &predicates {
                    for &b in &predicates {
                        cases += 1;
                        let got = relation(
                            domain,
                            IntegerComparison::new(a.0, a.1, a.2, a.3).unwrap(),
                            IntegerComparison::new(b.0, b.1, b.2, b.3).unwrap(),
                        );
                        assert_eq!(
                            got,
                            reference(domain, a, b),
                            "domain={domain:?}, a={a:?}, b={b:?}"
                        );
                    }
                }
            }
        }
        assert_eq!(cases, 110_700);
    }

    #[test]
    fn mixed_signed_unsigned_counterexample_and_real_disjoint_range() {
        let unsigned = IntegerComparison::new(BinOp::Lt, 1, 32, true).unwrap();
        let signed = IntegerComparison::new(BinOp::Gt, -1, 32, false).unwrap();
        let domain = (i32::MIN as i128, i32::MAX as i128);
        assert_eq!(relation(domain, unsigned, signed), None);
        let signed = IntegerComparison::new(BinOp::Lt, -1, 32, false).unwrap();
        assert_eq!(relation(domain, unsigned, signed), Some(Relation::Disjoint));
    }

    #[test]
    fn wide_endpoints_are_bounded_and_unsupported_domains_are_not_truncated() {
        let a = IntegerComparison::new(BinOp::Lt, -1, 64, true).unwrap();
        let b = IntegerComparison::new(BinOp::Eq, u64::MAX as i128, 64, true).unwrap();
        assert_eq!(
            relation((0, u64::MAX as i128), a, b),
            Some(Relation::Complementary)
        );
        for width in [0, 127, 128, u32::MAX] {
            assert!(IntegerComparison::new(BinOp::Eq, 0, width, true).is_none());
        }
        for op in [BinOp::Add, BinOp::LogicalAnd, BinOp::LogicalOr] {
            assert!(IntegerComparison::new(op, 0, 32, false).is_none());
        }
        assert!(IntegerComparison::new(BinOp::Eq, i128::MAX, 64, false).is_none());
    }
}
