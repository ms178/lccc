//! Shared argument/value rules for GNU stack-allocation builtins.
//!
//! The alignment is in BITS and the maximum-size argument is diagnostic
//! metadata, not an allocation limit. Never substitute a default alignment
//! for an expression which was not a syntactic integer literal.

use crate::common::types::{CType, target_is_32bit};
use crate::ir::reexports::IrConst;

pub(crate) fn arity(name: &str) -> Option<usize> {
    match name {
        "alloca" | "__builtin_alloca" => Some(1),
        "__builtin_alloca_with_align" => Some(2),
        "__builtin_alloca_with_align_and_max" => Some(3),
        _ => None,
    }
}

pub(crate) fn size_type() -> CType {
    if target_is_32bit() {
        CType::UInt
    } else {
        CType::ULong
    }
}

/// Apply the implicit size_t parameter conversion before checking constants.
/// GCC accepts e.g. 512.5 as 512 alignment bits and -1 as a maximum hint.
/// Preserve the real floating format rather than reading an I128 carrier as
/// integer bits or converting long double through its approximate f64 shadow.
pub(crate) fn size_constant(value: IrConst, source: &CType) -> Option<u64> {
    let converted = if source.is_integer() {
        value
    } else {
        let bytes = crate::common::const_eval::f128_bytes_of(&value, Some(source))?;
        crate::common::const_eval::f128_to_ctype(&bytes, &size_type())?
    };
    let mut bits = converted.to_u64()?;
    if source.is_unsigned() && source.size() < 8 {
        bits &= (1u64 << (source.size() * 8)) - 1;
    }
    Some(if target_is_32bit() {
        bits as u32 as u64
    } else {
        bits
    })
}

pub(crate) fn alignment_bytes(bits: u64) -> Option<usize> {
    // GCC's maximum bit alignment is (UINT_MAX >> 1) + 1 on all supported
    // targets; it also keeps the backend alignment arithmetic representable.
    (bits.is_power_of_two() && (8..=1 << 31).contains(&bits)).then_some((bits / 8) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloca_alignment_bits_are_bounded_powers_of_two() {
        for shift in 3..=31 {
            assert_eq!(alignment_bytes(1 << shift), Some(1 << (shift - 3)));
        }
        for bad in [0, 1, 2, 4, 7, 9, 24, 511, (1 << 31) + 1, 1 << 32, u64::MAX] {
            assert_eq!(alignment_bytes(bad), None);
        }
    }

    #[test]
    fn alloca_arity_is_a_closed_family() {
        assert_eq!(arity("alloca"), Some(1));
        assert_eq!(arity("__builtin_alloca"), Some(1));
        assert_eq!(arity("__builtin_alloca_with_align"), Some(2));
        assert_eq!(arity("__builtin_alloca_with_align_and_max"), Some(3));
        assert_eq!(arity("__builtin_alloca_with_align_and_maximum"), None);
    }
}
