//! Measured small memory queries. No widened search of an unknown buffer:
//! searches either observe only the first byte or use proven literal bytes.

use super::*;

pub(super) fn head_observation(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    head_only: bool,
) -> Option<()> {
    if !head_only
        || name != "memchr"
        || !shape(info, &[IrType::Ptr, IrType::I32, b.size_ty], IrType::Ptr)
        || facts.size(info.args[2])? == 0
    {
        return None;
    }
    let Operand::Value(base) = info.args[0] else {
        return None;
    };
    // All observations are ==/!= the input pointer. A later match and null
    // are indistinguishable there. Nonzero length licenses exactly one byte;
    // dynamic/zero lengths must not speculate a load from a null input.
    let byte = b.load(base, 0, IrType::U8);
    let needle = b.cast(info.args[1], IrType::I32, IrType::U8);
    let same = b.fresh();
    b.insts.push(Instruction::Cmp {
        dest: same,
        op: IrCmpOp::Eq,
        lhs: Operand::Value(byte),
        rhs: needle,
        ty: IrType::U8,
    });
    b.insts.push(Instruction::Select {
        dest: info.dest?,
        cond: Operand::Value(same),
        true_val: info.args[0],
        false_val: Operand::Const(IrConst::ptr_int(0)),
        ty: IrType::Ptr,
    });
    Some(())
}

pub(super) fn ordering(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    optimize_for_size: bool,
) -> Option<()> {
    if name != "memcmp"
        || b.target != Target::X86_64
        || optimize_for_size
        || !shape(info, &[IrType::Ptr, IrType::Ptr, b.size_ty], IrType::I32)
        || facts.size(info.args[2])? != 8
    {
        return None;
    }
    let (Operand::Value(left), Operand::Value(right)) = (info.args[0], info.args[1]) else {
        return None;
    };
    // On little-endian x86-64, byte swapping maps lexicographic unsigned-byte
    // order to unsigned word order. Only the sign, not libc's magnitude, is
    // specified by memcmp. Two exact eight-byte loads never cross its range.
    let mut words = [Value(0); 2];
    for (slot, base) in words.iter_mut().zip([left, right]) {
        let value = b.load(base, 0, IrType::U64);
        *slot = b.fresh();
        b.insts.push(Instruction::UnaryOp {
            dest: *slot,
            op: IrUnaryOp::Bswap,
            src: Operand::Value(value),
            ty: IrType::U64,
        });
    }
    let less = b.fresh();
    let greater = b.fresh();
    for (dest, op) in [(less, IrCmpOp::Ult), (greater, IrCmpOp::Ugt)] {
        b.insts.push(Instruction::Cmp {
            dest,
            op,
            lhs: Operand::Value(words[0]),
            rhs: Operand::Value(words[1]),
            ty: IrType::U64,
        });
    }
    b.insts.push(Instruction::BinOp {
        dest: info.dest?,
        op: IrBinOp::Sub,
        lhs: Operand::Value(greater),
        rhs: Operand::Value(less),
        ty: IrType::I32,
    });
    Some(())
}

fn size_constant(b: &Builder, n: usize) -> Option<Operand> {
    if b.size_ty == IrType::U32 && u32::try_from(n).is_err() {
        return None;
    }
    Some(Operand::Const(
        IrConst::I64(i64::try_from(n).ok()?).coerce_to(b.size_ty),
    ))
}

/// Formal conversion has happened before this pass. Refuse malformed known
/// constants rather than emitting a float/wide operand into a size_t compare.
/// Negative signed carriers represent the upper half of the unsigned range.
fn size_operand(b: &Builder, facts: &Facts<'_>, op: Operand) -> Option<Operand> {
    let Operand::Const(c) = facts.copy(op) else {
        return Some(op);
    };
    let n = match c {
        IrConst::I8(n) => i128::from(n),
        IrConst::I16(n) => i128::from(n),
        IrConst::I32(n) => i128::from(n),
        IrConst::I64(n) => i128::from(n),
        IrConst::I128(n) => n,
        IrConst::Zero => 0,
        _ => return None,
    };
    let bits = b.size_ty.size() * 8;
    if n < -(1i128 << (bits - 1)) || n > (1i128 << bits) - 1 {
        return None;
    }
    Some(Operand::Const(c.coerce_to(b.size_ty)))
}

pub(super) fn bounded_length(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
) -> Option<()> {
    if name != "strnlen" || !shape(info, &[IrType::Ptr, b.size_ty], b.size_ty) {
        return None;
    }
    let length = size_constant(b, facts.string(info.args[0])?.len())?;
    let bound = size_operand(b, facts, info.args[1])?;
    let below = b.fresh();
    b.insts.push(Instruction::Cmp {
        dest: below,
        op: IrCmpOp::Ult,
        lhs: bound,
        rhs: length,
        ty: b.size_ty,
    });
    b.insts.push(Instruction::Select {
        dest: info.dest?,
        cond: Operand::Value(below),
        true_val: bound,
        false_val: length,
        ty: b.size_ty,
    });
    Some(())
}

pub(super) fn literal_search(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    optimize_for_size: bool,
) -> Option<()> {
    if name != "memchr" || !shape(info, &[IrType::Ptr, IrType::I32, b.size_ty], IrType::Ptr) {
        return None;
    }
    let bytes = facts.bytes(info.args[0])?;
    let Operand::Value(base) = info.args[0] else {
        return None;
    };
    if let Some(needle) = facts.integer(info.args[1]) {
        // Preserve the raw storage after embedded NULs. If no occurrence is
        // known, retain the call rather than assume an unknown bound fits.
        let offset = bytes.iter().position(|&byte| byte == needle as u8)?;
        let position = size_constant(b, offset)?;
        let bound = size_operand(b, facts, info.args[2])?;
        let within = b.fresh();
        let found = b.address(base, offset);
        b.insts.push(Instruction::Cmp {
            dest: within,
            op: IrCmpOp::Ugt,
            lhs: bound,
            rhs: position,
            ty: b.size_ty,
        });
        b.insts.push(Instruction::Select {
            dest: info.dest?,
            cond: Operand::Value(within),
            true_val: Operand::Value(found),
            false_val: Operand::Const(IrConst::ptr_int(0)),
            ty: IrType::Ptr,
        });
        return Some(());
    }
    if optimize_for_size {
        return None;
    }
    let n = facts.size(info.args[2])?;
    if !(2..=8).contains(&n) {
        return None;
    }
    let bytes = bytes.get(..n)?;
    let mut first = Vec::new();
    for (offset, &byte) in bytes.iter().enumerate() {
        if !first.iter().any(|&(value, _)| value == byte) {
            first.push((byte, offset));
        }
    }
    // Four distinct bytes is the measured speed budget; long search tables,
    // arbitrary pointers and dynamic lengths remain outside this expansion.
    if first.len() > 4 {
        return None;
    }
    let needle = b.cast(info.args[1], IrType::I32, IrType::U8);
    let mut result = Operand::Const(IrConst::ptr_int(0));
    for (byte, offset) in first.into_iter().rev() {
        let equal = b.fresh();
        let dest = b.fresh();
        let address = b.address(base, offset);
        b.insts.push(Instruction::Cmp {
            dest: equal,
            op: IrCmpOp::Eq,
            lhs: needle,
            rhs: Operand::Const(IrConst::I8(byte as i8)),
            ty: IrType::U8,
        });
        b.insts.push(Instruction::Select {
            dest,
            cond: Operand::Value(equal),
            true_val: Operand::Value(address),
            false_val: result,
            ty: IrType::Ptr,
        });
        result = Operand::Value(dest);
    }
    b.copy_result(info, result);
    Some(())
}
