//! Correctly rounded finite complex constants, without a host complex ABI.
//!
//! Every component is an exact dyadic. Products and sums stay exact integers;
//! division rounds the resulting rational once, in the requested format.
//! In particular, this is NOT target-rounded `(a*c - b*d)` or the overflow-
//! prone target-rounded `(c*c + d*d)` approximation. Non-finite inputs and
//! zero denominators require complex-infinity rules and are not proven here.
//! As in GNU immediate folding, reducing precision again at the target's
//! subnormal boundary is a refusal, not permission to hide an underflow.

use super::{BigUint, F128_EMIN, encode_f128_rounded, mul_big, ratio_to_binary_rne, sub_shifted};

struct Dyadic {
    negative: bool,
    magnitude: BigUint,
    exponent: i32,
}

impl Dyadic {
    fn from_binary128(bytes: &[u8; 16]) -> Option<Self> {
        let raw = u128::from_le_bytes(*bytes);
        let biased = ((raw >> 112) & 0x7fff) as i32;
        if biased == 0x7fff {
            return None;
        }
        let mut significand = raw & ((1u128 << 112) - 1);
        if biased != 0 {
            significand |= 1u128 << 112;
        }
        // Remove trailing zeroes before multiplication. A power of two
        // consequently needs one limb, even when represented as binary128.
        let shift = if significand == 0 {
            0
        } else {
            significand.trailing_zeros()
        };
        significand >>= shift;
        let mut limbs = vec![
            significand as u32,
            (significand >> 32) as u32,
            (significand >> 64) as u32,
            (significand >> 96) as u32,
        ];
        normalize(&mut limbs);
        Some(Self {
            negative: raw >> 127 != 0,
            magnitude: BigUint { limbs },
            exponent: biased.max(1) - 16383 - 112 + shift as i32,
        })
    }

    fn product(&self, other: &Self) -> Self {
        Self {
            negative: self.negative ^ other.negative,
            magnitude: mul_big(&self.magnitude, &other.magnitude),
            exponent: self.exponent + other.exponent,
        }
    }

    fn sum(mut self, mut other: Self) -> Self {
        // Keep zero signs for the round-to-nearest addition rule: only two
        // negative zeroes sum to negative zero; exact cancellation is +0.
        if self.magnitude.is_zero() && other.magnitude.is_zero() {
            self.negative &= other.negative;
            return self;
        }
        if self.magnitude.is_zero() {
            return other;
        }
        if other.magnitude.is_zero() {
            return self;
        }
        let exponent = self.exponent.min(other.exponent);
        self.magnitude.shl((self.exponent - exponent) as u32);
        other.magnitude.shl((other.exponent - exponent) as u32);
        let (negative, mut limbs) = if self.negative == other.negative {
            let mut result =
                Vec::with_capacity(self.magnitude.limbs.len().max(other.magnitude.limbs.len()) + 1);
            let mut carry = 0u64;
            for i in 0..self.magnitude.limbs.len().max(other.magnitude.limbs.len()) {
                let sum = carry
                    + u64::from(*self.magnitude.limbs.get(i).unwrap_or(&0))
                    + u64::from(*other.magnitude.limbs.get(i).unwrap_or(&0));
                result.push(sum as u32);
                carry = sum >> 32;
            }
            if carry != 0 {
                result.push(carry as u32);
            }
            (self.negative, result)
        } else {
            if !super::cmp_shifted(&self.magnitude.limbs, &other.magnitude.limbs, 0) {
                std::mem::swap(&mut self, &mut other);
            }
            sub_shifted(&mut self.magnitude.limbs, &other.magnitude.limbs, 0);
            (
                self.negative && !self.magnitude.is_zero(),
                self.magnitude.limbs,
            )
        };
        normalize(&mut limbs);
        Self {
            negative,
            magnitude: BigUint { limbs },
            exponent,
        }
    }

    fn difference(self, mut other: Self) -> Self {
        other.negative = !other.negative;
        self.sum(other)
    }
}

fn normalize(limbs: &mut Vec<u32>) {
    while limbs.len() > 1 && limbs.last() == Some(&0) {
        limbs.pop();
    }
}

/// Finite `(a + bi) * (c + di)` or `(a + bi) / (c + di)`, selecting one
/// component. `format` is (significand precision, minimum normal exponent,
/// maximum exponent). Returns its exact binary128 representation AFTER one
/// rounding to that format, or None for an unproved/non-finite result.
pub(crate) fn finite_complex_component(
    lhs: [[u8; 16]; 2],
    rhs: [[u8; 16]; 2],
    divide: bool,
    imaginary: bool,
    format: (u32, i32, i32),
) -> Option<[u8; 16]> {
    let [a, b] = lhs.map(|bytes| Dyadic::from_binary128(&bytes));
    let [c, d] = rhs.map(|bytes| Dyadic::from_binary128(&bytes));
    let (a, b, c, d) = (a?, b?, c?, d?);
    let numerator = match (divide, imaginary) {
        (false, false) => a.product(&c).difference(b.product(&d)),
        (false, true) => a.product(&d).sum(b.product(&c)),
        (true, false) => a.product(&c).sum(b.product(&d)),
        (true, true) => b.product(&c).difference(a.product(&d)),
    };
    let denominator = if divide {
        c.product(&c).sum(d.product(&d))
    } else {
        Dyadic {
            negative: false,
            magnitude: BigUint { limbs: vec![1] },
            exponent: 0,
        }
    };
    if denominator.magnitude.is_zero() {
        return None;
    }
    let (precision, emin, emax) = format;
    let (mut mantissa, mut exponent) = ratio_to_binary_rne(
        numerator.magnitude,
        denominator.magnitude,
        numerator.exponent - denominator.exponent,
        precision,
        // First round to the significand precision with unrestricted lower
        // exponent, like GNU's MPC fold. Its subsequent format conversion
        // must preserve that value; rounding a tiny result twice is refused.
        i32::MIN,
        emax,
    )?;
    let minimum_quantum = emin - (precision as i32 - 1);
    if mantissa != 0 && exponent < minimum_quantum {
        let shift = (minimum_quantum - exponent) as u32;
        if shift > mantissa.trailing_zeros() {
            return None;
        }
        mantissa >>= shift;
        exponent = minimum_quantum;
    }
    // The rounded float/double/x87 value is exact in binary128, including
    // subnormals. Encode directly instead of rounding it a second time.
    let sign = u128::from(numerator.negative) << 127;
    if mantissa == 0 {
        return Some(sign.to_le_bytes());
    }
    let msb = 127 - mantissa.leading_zeros();
    if exponent + (msb as i32) < F128_EMIN {
        return Some((sign | (mantissa << (exponent - (F128_EMIN - 112)))).to_le_bytes());
    }
    let shift = 112 - msb;
    Some(encode_f128_rounded(
        numerator.negative,
        mantissa << shift,
        exponent - shift as i32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::long_double::{
        f64_to_f128_bytes_lossless as image, f128_bytes_to_f64 as value,
        parse_long_double_to_f128_bytes as parse,
    };

    #[test]
    fn complex_products_round_once_after_cancellation() {
        // Rounded scalar products would incorrectly cancel to zero.
        let result = finite_complex_component(
            [image(134217729.0), image(134217728.0)],
            [image(134217727.0), image(134217728.0)],
            false,
            false,
            (53, -1022, 1023),
        )
        .unwrap();
        assert_eq!(value(&result), -1.0);
        let result = finite_complex_component(
            [
                parse("0x10000000000000001p0"),
                parse("0x10000000000000000p0"),
            ],
            [
                parse("0xffffffffffffffffp0"),
                parse("0x10000000000000000p0"),
            ],
            false,
            false,
            (113, -16382, 16383),
        )
        .unwrap();
        assert_eq!(value(&result), -1.0);
    }

    #[test]
    fn complex_division_never_overflows_an_intermediate() {
        for text in ["0x1p16000", "0x1p-16000"] {
            let x = parse(text);
            let result =
                finite_complex_component([x, x], [x, x], true, false, (113, -16382, 16383))
                    .unwrap();
            assert_eq!(result, image(1.0));
        }
        assert_eq!(
            value(
                &finite_complex_component(
                    [image(1024.0), image(512.0)],
                    [image(2.0), image(1.0)],
                    true,
                    false,
                    (53, -1022, 1023)
                )
                .unwrap()
            ),
            512.0
        );
    }

    #[test]
    fn complex_rounding_covers_ties_subnormals_and_zero_sign() {
        let one = [image(1.0), image(0.0)];
        for (x, expected) in [
            (1.0 + 2f64.powi(-24), 1.0f32),
            (1.0 + 3.0 * 2f64.powi(-24), f32::from_bits(0x3f800002)),
            (2f64.powi(-149), f32::from_bits(1)),
            (2f64.powi(-148), f32::from_bits(2)),
        ] {
            let r = finite_complex_component(
                [image(x), image(0.0)],
                one,
                false,
                false,
                (24, -126, 127),
            )
            .unwrap();
            assert_eq!(value(&r), f64::from(expected));
        }
        // These have finite IEEE results but GNU constant folding refuses
        // the extra target-subnormal rounding, including a lost nonzero.
        for tiny in [2f64.powi(-150), 3.0 * 2f64.powi(-150)] {
            assert!(
                finite_complex_component(
                    [image(tiny), image(0.0)],
                    one,
                    false,
                    false,
                    (24, -126, 127)
                )
                .is_none()
            );
        }
        let r = finite_complex_component(
            [image(-0.0), image(0.0)],
            one,
            false,
            false,
            (53, -1022, 1023),
        )
        .unwrap();
        assert_eq!(r, image(-0.0));
        for bad in [f64::INFINITY, f64::NAN] {
            assert!(
                finite_complex_component(
                    [image(bad), image(0.0)],
                    one,
                    false,
                    false,
                    (53, -1022, 1023)
                )
                .is_none()
            );
        }
        assert!(
            finite_complex_component(one, [image(0.0); 2], true, false, (53, -1022, 1023))
                .is_none()
        );
    }
}
