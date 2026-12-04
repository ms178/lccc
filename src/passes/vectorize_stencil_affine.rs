//! Range-checked affine offsets for the stencil vectorizer.
//!
//! Coefficients describe pointer-width modular arithmetic. Before a narrower
//! intermediate is widened, every executed value must fit its declared domain:
//! `(u8)i` and `(u32)(i * 4)` are not unbounded affine addresses. The proof uses
//! the scalar loop's actual IV range, not the packed iteration counter.
use super::*;

#[derive(Debug, Clone, Copy)]
pub(super) struct IvAffine {
    pub(super) scale: i64,
    pub(super) const_bytes: i64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct IvRange {
    min: i128,
    max: i128,
}

fn type_range(ty: IrType) -> Option<IvRange> {
    let max = integer_cmp_domain_max(ty, !ty.is_unsigned())?;
    Some(IvRange {
        min: if ty.is_unsigned() { 0 } else { -max - 1 },
        max,
    })
}

fn contains(ty: IrType, min: i128, max: i128) -> bool {
    type_range(ty).is_some_and(|r| min >= r.min && max <= r.max)
}

/// Bound the unit-step loop `i + k < limit`, including the final header
/// evaluation. A negative k can permit IV wrap before the exit: refuse unless
/// the invariant limit proves otherwise. The packed trip subtraction must fit
/// on positive-trip paths; nonpositive paths are explicitly selected to zero.
pub(super) fn loop_range(
    iv_ty: IrType,
    start: i64,
    k: i64,
    limit: &Operand,
    op: IrCmpOp,
) -> Option<IvRange> {
    if !strict_cmp_matches_integer_type(iv_ty, op) {
        return None;
    }
    let initial_cmp = i128::from(start.checked_add(k)?);
    let domain = type_range(iv_ty)?;
    let max_limit = match limit {
        Operand::Const(c) => integer_const_in_cmp_domain(*c, iv_ty, op == IrCmpOp::Slt)?,
        Operand::Value(_) => domain.max,
    };
    let start = i128::from(start);
    let last_header = start.max(max_limit - i128::from(k));
    if !contains(iv_ty, start, last_header)
        || !contains(iv_ty, initial_cmp, initial_cmp)
        || (max_limit - initial_cmp).max(0) > domain.max
    {
        return None;
    }
    Some(IvRange {
        min: start,
        max: start.max(last_header - 1),
    })
}

fn integer(c: &IrConst) -> Option<i64> {
    i64::try_from(c.to_i128()?).ok()
}

impl IvAffine {
    fn fits(self, range: IvRange, ty: IrType) -> bool {
        if !ty.is_integer() {
            return false;
        }
        // Arithmetic at or above pointer width preserves the low address bits.
        // Narrow arithmetic/casts must preserve the mathematical value before
        // extension, including its signed interpretation.
        if ty.size() as usize >= crate::common::types::target_ptr_size() {
            return true;
        }
        let eval = |i: i128| {
            i.checked_mul(i128::from(self.scale))?
                .checked_add(i128::from(self.const_bytes))
        };
        let (Some(a), Some(b)) = (eval(range.min), eval(range.max)) else {
            return false;
        };
        contains(ty, a.min(b), a.max(b))
    }
}

pub(super) fn operand(
    func: &IrFunction,
    loop_blocks: &FxHashSet<usize>,
    op: &Operand,
    iv: Value,
    range: IvRange,
    depth: u32,
) -> Option<IvAffine> {
    if depth > 8 {
        return None;
    }
    let value = match op {
        Operand::Const(c) => {
            return Some(IvAffine {
                scale: 0,
                const_bytes: integer(c)?,
            });
        }
        Operand::Value(v) if *v == iv => {
            return Some(IvAffine {
                scale: 1,
                const_bytes: 0,
            });
        }
        Operand::Value(v) => *v,
    };
    let mut def = None;
    for &bi in loop_blocks {
        for inst in &func.blocks.get(bi)?.instructions {
            if inst.dest() == Some(value) && def.replace(inst).is_some() {
                return None;
            }
        }
    }
    let recurse = |op: &Operand| operand(func, loop_blocks, op, iv, range, depth + 1);
    match def? {
        Instruction::Copy { src, .. } => recurse(src),
        Instruction::Cast {
            src,
            from_ty,
            to_ty,
            ..
        } => {
            let inner = recurse(src)?;
            (inner.fits(range, *from_ty) && inner.fits(range, *to_ty)).then_some(inner)
        }
        Instruction::BinOp {
            op, lhs, rhs, ty, ..
        } => {
            let (l, r) = (recurse(lhs)?, recurse(rhs)?);
            let out = match op {
                IrBinOp::Add => IvAffine {
                    scale: l.scale.checked_add(r.scale)?,
                    const_bytes: l.const_bytes.checked_add(r.const_bytes)?,
                },
                IrBinOp::Sub => IvAffine {
                    scale: l.scale.checked_sub(r.scale)?,
                    const_bytes: l.const_bytes.checked_sub(r.const_bytes)?,
                },
                IrBinOp::Mul if l.scale == 0 || r.scale == 0 => IvAffine {
                    scale: l
                        .scale
                        .checked_mul(r.const_bytes)?
                        .checked_add(r.scale.checked_mul(l.const_bytes)?)?,
                    const_bytes: l.const_bytes.checked_mul(r.const_bytes)?,
                },
                IrBinOp::Shl
                    if r.scale == 0
                        && (0..=16).contains(&r.const_bytes)
                        && r.const_bytes < (ty.size() * 8) as i64 =>
                {
                    let factor = 1i64 << r.const_bytes;
                    // checked_shl checks only the COUNT, not discarded bits.
                    IvAffine {
                        scale: l.scale.checked_mul(factor)?,
                        const_bytes: l.const_bytes.checked_mul(factor)?,
                    }
                }
                _ => return None,
            };
            out.fits(range, *ty).then_some(out)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offset(insts: Vec<Instruction>, range: IvRange) -> Option<IvAffine> {
        let mut f = IrFunction::new("stencil_offset".into(), IrType::Void, vec![], false);
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: insts,
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: vec![],
        });
        operand(
            &f,
            &[0].into_iter().collect(),
            &Operand::Value(Value(2)),
            Value(0),
            range,
            0,
        )
    }

    #[test]
    fn stencil_affine_casts_need_a_range_proof_not_just_integer_types() {
        for (from_ty, to_ty, max, accept) in [
            (IrType::I32, IrType::U8, 255, true),
            (IrType::I32, IrType::U8, 256, false),
            (IrType::I32, IrType::I8, 127, true),
            (IrType::I32, IrType::I8, 128, false),
            (IrType::U32, IrType::I32, i128::from(i32::MAX), true),
            (IrType::U32, IrType::I32, i128::from(u32::MAX), false),
            (IrType::I32, IrType::I64, i128::from(i32::MAX), true),
            (IrType::I32, IrType::F64, 127, false),
        ] {
            let insts = vec![Instruction::Cast {
                dest: Value(2),
                src: Operand::Value(Value(0)),
                from_ty,
                to_ty,
            }];
            assert_eq!(
                offset(insts, IvRange { min: 0, max }).is_some(),
                accept,
                "{from_ty:?} -> {to_ty:?}, max={max}"
            );
        }
    }

    #[test]
    fn stencil_affine_arithmetic_cannot_wrap_before_extension() {
        for (ty, max, accept) in [
            (IrType::U32, i128::from(u32::MAX) / 4, true),
            (IrType::U32, i128::from(u32::MAX) / 4 + 1, false),
            (IrType::I32, i128::from(i32::MAX) / 4 + 1, false),
            (IrType::I64, i128::from(i32::MAX), true),
        ] {
            for op in [IrBinOp::Mul, IrBinOp::Shl] {
                let insts = vec![Instruction::BinOp {
                    dest: Value(2),
                    op,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Const(IrConst::I64(if op == IrBinOp::Shl { 2 } else { 4 })),
                    ty,
                }];
                assert_eq!(
                    offset(insts, IvRange { min: 0, max }).is_some(),
                    accept,
                    "{ty:?}/{op:?}"
                );
            }
        }
        let huge_shift = vec![
            Instruction::BinOp {
                dest: Value(1),
                op: IrBinOp::Mul,
                lhs: Operand::Value(Value(0)),
                rhs: Operand::Const(IrConst::I64(i64::MAX)),
                ty: IrType::I64,
            },
            Instruction::BinOp {
                dest: Value(2),
                op: IrBinOp::Shl,
                lhs: Operand::Value(Value(1)),
                rhs: Operand::Const(IrConst::I64(2)),
                ty: IrType::I64,
            },
        ];
        assert!(offset(huge_shift, IvRange { min: 0, max: 1 }).is_none());
    }

    #[test]
    fn stencil_affine_loop_range_includes_the_final_comparison() {
        let dynamic = Operand::Value(Value(99));
        assert!(loop_range(IrType::I32, 1, 1, &dynamic, IrCmpOp::Slt).is_some());
        assert!(loop_range(IrType::U32, 0, 1, &dynamic, IrCmpOp::Ult).is_some());
        assert!(loop_range(IrType::I32, 1, -1, &dynamic, IrCmpOp::Slt).is_none());
        assert!(loop_range(IrType::I32, -1, 0, &dynamic, IrCmpOp::Slt).is_none());
        assert!(loop_range(IrType::U32, 0, 0, &dynamic, IrCmpOp::Slt).is_none());
        assert!(
            loop_range(
                IrType::I32,
                1,
                -1,
                &Operand::Const(IrConst::I32(100)),
                IrCmpOp::Slt
            )
            .is_some()
        );
        assert!(loop_range(IrType::I64, i64::MAX, 1, &dynamic, IrCmpOp::Slt).is_none());
    }
}
