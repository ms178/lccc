//! Bounded string-library identities after inlining.
//!
//! The existing literal-comparison fold retains its sign/magnitude policy.
//! This pass adds searches, spans, identity/zero-length cases and literal
//! offsets. It neither speculates a load nor invents a library call. Argument
//! evaluation has already happened in IR, so replacing a call does not drop
//! volatile reads, calls or increments in its arguments.
//!
//! Only `CallInfo::assume_library` grants permission. A symbol's spelling is
//! not evidence: TU definitions, asm redirects and -fno-builtin are resolved
//! by builtin_policy before this pass. Facts follow unique Copy definitions
//! and byte GEPs, never integer casts, loads, mutable globals or phi guesses.

use crate::common::fx_hash::FxHashMap;
use crate::common::types::IrType;
use crate::ir::reexports::{
    CallInfo, Instruction, IrBinOp, IrConst, IrFunction, IrModule, Operand, Value,
};

#[derive(Clone, Copy)]
enum Def {
    Literal(usize),
    Copy(Operand),
    Offset(Value, Operand, bool),
}

/// A second definition invalidates a fact, including a later supported def
/// following an unsupported one. The pass also works on non-SSA test inputs.
struct Facts<'a> {
    defs: Vec<Option<Def>>,
    literals: &'a [Vec<u8>],
}

impl<'a> Facts<'a> {
    fn new(
        func: &IrFunction,
        labels: &FxHashMap<&str, usize>,
        literals: &'a [Vec<u8>],
        pointer_size: usize,
    ) -> Self {
        let size = func.max_value_id() as usize + 1;
        let mut defs = vec![None; size];
        let mut seen = vec![false; size];
        for inst in func.blocks.iter().flat_map(|block| &block.instructions) {
            let Some(dest) = inst.dest() else { continue };
            let id = dest.0 as usize;
            if seen[id] {
                defs[id] = None;
                continue;
            }
            seen[id] = true;
            defs[id] = match inst {
                Instruction::GlobalAddr { name, .. } => {
                    labels.get(name.as_str()).copied().map(Def::Literal)
                }
                Instruction::Copy { src, .. } => Some(Def::Copy(*src)),
                Instruction::GetElementPtr { base, offset, .. } => {
                    Some(Def::Offset(*base, *offset, false))
                }
                // Lowering also spells char-pointer arithmetic as a native-
                // width integer Add/Sub. Accept only that width and only if
                // the eventual base resolves to a literal without casts.
                Instruction::BinOp {
                    op: op @ (IrBinOp::Add | IrBinOp::Sub),
                    lhs: Operand::Value(base),
                    rhs,
                    ty,
                    ..
                } if ty.is_integer() && ty.size() == pointer_size => {
                    Some(Def::Offset(*base, *rhs, *op == IrBinOp::Sub))
                }
                Instruction::BinOp {
                    op: IrBinOp::Add,
                    lhs: Operand::Const(amount),
                    rhs: Operand::Value(base),
                    ty,
                    ..
                } if ty.is_integer() && ty.size() == pointer_size => {
                    Some(Def::Offset(*base, Operand::Const(*amount), false))
                }
                // Pointer-to-pointer casts retain every address bit. Do not
                // follow pointer -> integer -> pointer chains (i686 included).
                Instruction::Cast {
                    src,
                    from_ty: IrType::Ptr,
                    to_ty: IrType::Ptr,
                    ..
                } => Some(Def::Copy(*src)),
                _ => None,
            };
        }
        Self { defs, literals }
    }

    fn definition(&self, value: Value) -> Option<Def> {
        self.defs.get(value.0 as usize).copied().flatten()
    }

    fn copy(&self, mut op: Operand) -> Operand {
        // Bound malformed cycles and pathological chains without recursion or
        // a function-sized fixed point. Failure to resolve loses only a fold.
        for _ in 0..64 {
            let Operand::Value(value) = op else { break };
            let Some(Def::Copy(next)) = self.definition(value) else {
                break;
            };
            if next == op {
                break;
            }
            op = next;
        }
        op
    }

    fn integer(&self, op: Operand) -> Option<i64> {
        match self.copy(op) {
            Operand::Const(IrConst::I8(n)) => Some(i64::from(n)),
            Operand::Const(IrConst::I16(n)) => Some(i64::from(n)),
            Operand::Const(IrConst::I32(n)) => Some(i64::from(n)),
            Operand::Const(IrConst::I64(n)) => Some(n),
            Operand::Const(IrConst::I128(n)) => i64::try_from(n).ok(),
            Operand::Const(IrConst::Zero) => Some(0),
            _ => None,
        }
    }

    fn size(&self, op: Operand) -> Option<usize> {
        usize::try_from(self.integer(op)?).ok()
    }

    fn bytes(&self, mut op: Operand) -> Option<&'a [u8]> {
        let mut offset = 0i64;
        // Track the extrema of every intermediate pointer as well as its
        // final offset: (literal - 1) + 1 is NOT a valid provenance proof.
        let (mut low, mut high) = (0i64, 0i64);
        for _ in 0..64 {
            let Operand::Value(value) = op else {
                return None;
            };
            match self.definition(value)? {
                Def::Literal(index) => {
                    let bytes = self.literals.get(index)?;
                    let length = i64::try_from(bytes.len()).ok()?;
                    // Reverse traversal sums suffixes. All intermediate
                    // prefixes = final offset - suffix; include prefix zero.
                    if offset.checked_sub(high)? < 0 || offset.checked_sub(low)? > length {
                        return None;
                    }
                    // One-past is a legal pointer, but exposes no byte.
                    return bytes.get(usize::try_from(offset).ok()?..);
                }
                Def::Copy(next) => op = next,
                Def::Offset(base, amount, subtract) => {
                    let amount = self.integer(amount)?;
                    let amount = if subtract {
                        amount.checked_neg()?
                    } else {
                        amount
                    };
                    offset = offset.checked_add(amount)?;
                    low = low.min(offset);
                    high = high.max(offset);
                    op = Operand::Value(base);
                }
            }
        }
        None
    }

    fn string(&self, op: Operand) -> Option<&'a [u8]> {
        let bytes = self.bytes(op)?;
        let nul = bytes.iter().position(|&byte| byte == 0)?;
        Some(&bytes[..nul])
    }
}

fn known_callee(name: &str) -> bool {
    matches!(
        name,
        "strlen"
            | "strnlen"
            | "strchr"
            | "strrchr"
            | "memchr"
            | "strstr"
            | "strpbrk"
            | "strspn"
            | "strcspn"
            | "strcmp"
            | "strncmp"
            | "memcmp"
            | "bcmp"
            | "memmove"
            | "mempcpy"
            | "strcat"
            | "strncat"
            | "strncpy"
            | "stpncpy"
    )
}

fn shape(info: &CallInfo, types: &[IrType], result: IrType) -> bool {
    !info.is_variadic
        && !info.is_sret
        && !info.ret_is_vector128
        && !info.ret_is_f128_sse
        && info.args.len() == types.len()
        && info.num_fixed_args == types.len()
        && info.arg_types == types
        && info.return_type == result
        && info.struct_arg_sizes.iter().all(Option::is_none)
}

fn constant(dest: Value, value: i64, ty: IrType) -> Instruction {
    Instruction::Copy {
        dest,
        src: Operand::Const(IrConst::I64(value).coerce_to(ty)),
    }
}

fn pointer(dest: Value, base: Operand, offset: usize) -> Option<Instruction> {
    if offset == 0 {
        Some(Instruction::Copy { dest, src: base })
    } else {
        let Operand::Value(base) = base else {
            return None;
        };
        Some(Instruction::GetElementPtr {
            dest,
            base,
            offset: Operand::Const(IrConst::ptr_int(i64::try_from(offset).ok()?)),
            ty: IrType::I8,
        })
    }
}

fn found(dest: Value, base: Operand, index: Option<usize>) -> Option<Instruction> {
    match index {
        Some(index) => pointer(dest, base, index),
        None => Some(constant(dest, 0, IrType::Ptr)),
    }
}

/// Linear-time constant substring search. A repeated-prefix literal must not
/// turn source size N into N² compiler work. Small strings take the same path;
/// the prefix table is bounded by bytes the TU already contains.
fn substring(text: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > text.len() {
        return None;
    }
    let mut prefix = vec![0usize; needle.len()];
    let mut matched = 0;
    for i in 1..needle.len() {
        while matched > 0 && needle[i] != needle[matched] {
            matched = prefix[matched - 1];
        }
        if needle[i] == needle[matched] {
            matched += 1;
        }
        prefix[i] = matched;
    }
    matched = 0;
    for (i, &byte) in text.iter().enumerate() {
        while matched > 0 && byte != needle[matched] {
            matched = prefix[matched - 1];
        }
        if byte == needle[matched] {
            matched += 1;
        }
        if matched == needle.len() {
            return Some(i + 1 - matched);
        }
    }
    None
}

fn byte_set(bytes: &[u8]) -> [bool; 256] {
    let mut set = [false; 256];
    for &byte in bytes {
        set[byte as usize] = true;
    }
    set
}

fn fold_search(
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    size_ty: IrType,
) -> Option<Instruction> {
    let dest = info.dest?;
    let args = &info.args;
    match name {
        "strchr" | "strrchr" if shape(info, &[IrType::Ptr, IrType::I32], IrType::Ptr) => {
            let text = facts.string(args[0])?;
            let needle = facts.integer(args[1])? as u8;
            // The implicit or embedded terminating NUL is itself searchable.
            let position = if needle == 0 {
                Some(text.len())
            } else if name == "strchr" {
                text.iter().position(|&c| c == needle)
            } else {
                text.iter().rposition(|&c| c == needle)
            };
            found(dest, args[0], position)
        }
        "memchr" if shape(info, &[IrType::Ptr, IrType::I32, size_ty], IrType::Ptr) => {
            let length = facts.size(args[2])?;
            if length == 0 {
                return Some(constant(dest, 0, IrType::Ptr));
            }
            let text = facts.bytes(args[0])?.get(..length)?;
            let needle = facts.integer(args[1])? as u8;
            found(dest, args[0], text.iter().position(|&c| c == needle))
        }
        "strstr" if shape(info, &[IrType::Ptr, IrType::Ptr], IrType::Ptr) => {
            let needle = facts.string(args[1])?;
            if needle.is_empty() {
                return pointer(dest, args[0], 0);
            }
            let text = facts.string(args[0])?;
            found(dest, args[0], substring(text, needle))
        }
        "strpbrk" if shape(info, &[IrType::Ptr, IrType::Ptr], IrType::Ptr) => {
            let text = facts.string(args[0]);
            let set = facts.string(args[1]);
            if text == Some(&[]) || set == Some(&[]) {
                return Some(constant(dest, 0, IrType::Ptr));
            }
            let (text, set) = (text?, byte_set(set?));
            found(dest, args[0], text.iter().position(|&c| set[c as usize]))
        }
        _ => None,
    }
}

fn fold_length(
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    size_ty: IrType,
) -> Option<Instruction> {
    let dest = info.dest?;
    let args = &info.args;
    let length = match name {
        "strlen" if shape(info, &[IrType::Ptr], size_ty) => facts.string(args[0])?.len(),
        "strnlen" if shape(info, &[IrType::Ptr, size_ty], size_ty) => {
            let limit = facts.size(args[1])?;
            if limit == 0 {
                0
            } else {
                facts.string(args[0])?.len().min(limit)
            }
        }
        "strspn" | "strcspn" if shape(info, &[IrType::Ptr, IrType::Ptr], size_ty) => {
            let text = facts.string(args[0]);
            let set = facts.string(args[1]);
            if text == Some(&[]) || (name == "strspn" && set == Some(&[])) {
                0
            } else {
                let (text, set) = (text?, byte_set(set?));
                text.iter()
                    .take_while(|&&c| set[c as usize] == (name == "strspn"))
                    .count()
            }
        }
        _ => return None,
    };
    Some(constant(dest, i64::try_from(length).ok()?, size_ty))
}

fn fold_compare(
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    size_ty: IrType,
) -> Option<Instruction> {
    let dest = info.dest?;
    let types: &[IrType] = match name {
        "strcmp" => &[IrType::Ptr, IrType::Ptr],
        "strncmp" | "memcmp" | "bcmp" => &[IrType::Ptr, IrType::Ptr, size_ty],
        _ => return None,
    };
    if !shape(info, types, IrType::I32) {
        return None;
    }
    let args = &info.args;
    let same = facts.copy(args[0]) == facts.copy(args[1]);
    let limit = args.get(2).and_then(|&op| facts.size(op));
    if same || limit == Some(0) {
        return Some(constant(dest, 0, IrType::I32));
    }
    let (left, right) = if name == "strcmp" || name == "strncmp" {
        (facts.string(args[0])?, facts.string(args[1])?)
    } else {
        let limit = limit?;
        (
            facts.bytes(args[0])?.get(..limit)?,
            facts.bytes(args[1])?.get(..limit)?,
        )
    };
    // Preserve the pre-existing refusal to choose a vendor's nonzero
    // strncmp magnitude (GCC and LLVM differ). Equality is unambiguous.
    let order = if name == "strncmp" {
        let n = limit?;
        left[..left.len().min(n)].cmp(&right[..right.len().min(n)])
    } else {
        left.cmp(right)
    };
    if name == "strncmp" && !order.is_eq() {
        return None;
    }
    let sign = match order {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    Some(constant(dest, sign, IrType::I32))
}

fn fold_no_write(
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    size_ty: IrType,
) -> Option<Instruction> {
    let dest = info.dest?;
    let args = &info.args;
    let identity = match name {
        "memmove" | "mempcpy" | "strncat" | "strncpy" | "stpncpy"
            if shape(info, &[IrType::Ptr, IrType::Ptr, size_ty], IrType::Ptr) =>
        {
            facts.size(args[2]) == Some(0)
                || (name == "memmove" && facts.copy(args[0]) == facts.copy(args[1]))
                || (name == "strncat" && facts.string(args[1]) == Some(&[]))
        }
        "strcat" if shape(info, &[IrType::Ptr, IrType::Ptr], IrType::Ptr) => {
            facts.string(args[1]) == Some(&[])
        }
        _ => false,
    };
    identity.then_some(Instruction::Copy {
        dest,
        src: *args.first()?,
    })
}

pub(crate) fn run(module: &mut IrModule, size_t_is_u32: bool) -> usize {
    let size_ty = if size_t_is_u32 {
        IrType::U32
    } else {
        IrType::U64
    };
    let mut labels = FxHashMap::default();
    let mut literals = Vec::new();
    for (label, text) in &module.string_literals {
        // One C execution byte per Rust char, NOT the UTF-8 encoding. Decline
        // a representation outside that established narrow-literal contract.
        if let Some(mut bytes) = text
            .chars()
            .map(|c| u8::try_from(c as u32).ok())
            .collect::<Option<Vec<_>>>()
        {
            bytes.push(0);
            labels.insert(label.as_str(), literals.len());
            literals.push(bytes);
        }
    }
    let mut total = 0;
    for func in &mut module.functions {
        if func.is_declaration || !func.blocks.iter().flat_map(|b| &b.instructions).any(|i| {
            matches!(i, Instruction::Call { func, info } if info.assume_library && known_callee(func))
        }) { continue; }
        let facts = Facts::new(func, &labels, &literals, if size_t_is_u32 { 4 } else { 8 });
        for block in &mut func.blocks {
            for inst in &mut block.instructions {
                let Instruction::Call { func: name, info } = inst else {
                    continue;
                };
                if !info.assume_library {
                    continue;
                }
                let replacement = fold_search(name, info, &facts, size_ty)
                    .or_else(|| fold_length(name, info, &facts, size_ty))
                    .or_else(|| fold_compare(name, info, &facts, size_ty))
                    .or_else(|| fold_no_write(name, info, &facts, size_ty));
                if let Some(replacement) = replacement {
                    *inst = replacement;
                    total += 1;
                }
            }
        }
    }
    total
}

#[cfg(test)]
#[path = "library_fold_tests.rs"]
mod tests;
