//! Bounded string-library identities after inlining.
//!
//! The existing literal-comparison fold retains its sign/magnitude policy.
//! This pass adds searches, spans, identity/zero-length cases and literal
//! offsets. The expansion module admits exact-range small accesses and separately
//! policy-checked replacement calls. Argument evaluation already happened in IR,
//! so replacing a call does not drop
//! volatile reads, calls or increments in its arguments.
//!
//! Only `CallInfo::assume_library` grants permission. A symbol's spelling is
//! not evidence: TU definitions, asm redirects and -fno-builtin are resolved
//! by builtin_policy before this pass. Facts follow unique Copy definitions
//! and byte GEPs, never integer casts, loads, mutable globals or phi guesses.

use crate::backend::Target;
use crate::backend::x86::isa::X86Isa;
use crate::common::fx_hash::{FxHashMap, FxHashSet};

mod guard;
mod rewrite;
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
    defs: FxHashMap<Value, Option<Def>>,
    literals: &'a [Vec<u8>],
}

impl<'a> Facts<'a> {
    fn new(
        func: &IrFunction,
        labels: &FxHashMap<&str, usize>,
        literals: &'a [Vec<u8>],
        pointer_size: usize,
    ) -> Self {
        // IDs can be sparse and the allocator cache can be stale. Allocate
        // in proportion to actual definitions, not the highest/cached ID.
        let mut defs = FxHashMap::default();
        for inst in func.blocks.iter().flat_map(|block| &block.instructions) {
            if let Instruction::InlineAsm { outputs, .. } = inst {
                for (_, dest, _) in outputs {
                    defs.insert(*dest, None);
                }
            }
            let Some(dest) = inst.dest() else { continue };
            let entry = match defs.entry(dest) {
                std::collections::hash_map::Entry::Vacant(entry) => entry,
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.insert(None);
                    continue;
                }
            };
            entry.insert(match inst {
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
            });
        }
        Self { defs, literals }
    }

    fn definition(&self, value: Value) -> Option<Def> {
        self.defs.get(&value).copied().flatten()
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
            | "strcpy"
            | "stpcpy"
            | "sprintf"
            | "snprintf"
            | "fread"
            | "fwrite"
            | "free"
    )
}

fn scalar_abi(info: &CallInfo) -> bool {
    info.calling_convention == Default::default()
        && !info.is_fastcall
        && info.regparm.is_none()
        && !info.is_sret
        && !info.ret_is_vector128
        && !info.ret_is_f128_sse
        && info.ret_eightbyte_classes.is_empty()
        && info.struct_arg_sizes.iter().all(Option::is_none)
        && info.struct_arg_aligns.iter().all(Option::is_none)
        && info.struct_arg_classes.iter().all(Vec::is_empty)
        && info.struct_arg_fp_agg_classes.iter().all(Option::is_none)
        && info.struct_arg_is_f128_sse.iter().all(|&flag| !flag)
}

fn shape(info: &CallInfo, types: &[IrType], result: IrType) -> bool {
    scalar_abi(info)
        && !info.is_variadic
        && info.args.len() == types.len()
        && info.num_fixed_args == types.len()
        && info.arg_types == types
        && info.return_type == result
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

/// Results observed only as zero/nonzero, unused results, and memchr results
/// compared only with their original source. Every surviving use must qualify;
/// a cast, return, phi, store or second full-value reader defeats the proof.
fn observations(
    func: &IrFunction,
    facts: &Facts<'_>,
    size_ty: IrType,
) -> (FxHashSet<u32>, FxHashSet<u32>, FxHashSet<u32>) {
    let mut candidates: FxHashSet<u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::Call { func, info }
                if info.assume_library
                    && matches!(func.as_str(), "strlen" | "strnlen" | "memcmp" | "bcmp") =>
            {
                info.dest.map(|v| v.0)
            }
            _ => None,
        })
        .collect();
    let mut unused: FxHashSet<u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.instructions)
        .filter_map(|inst| match inst {
            Instruction::Call { func, info } if func == "free" && info.assume_library => {
                info.dest.map(|v| v.0)
            }
            _ => None,
        })
        .collect();
    let mut heads: FxHashMap<u32, Operand> = func
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .filter_map(|inst| match inst {
            Instruction::Call { func, info } if info.assume_library && func == "memchr" => {
                Some((info.dest?.0, facts.copy(*info.args.first()?)))
            }
            _ => None,
        })
        .collect();
    // Multiple definitions (including asm outputs) invalidate the observation
    // proof even in non-SSA input. Neither the result nor its source may be
    // redefined: the same value ID could otherwise name a different pointer
    // at the later comparison. Copy normalization already requires uniqueness.
    if !heads.is_empty() {
        let mut definitions: FxHashMap<u32, usize> = heads.keys().map(|&id| (id, 0)).collect();
        for &base in heads.values() {
            if let Operand::Value(v) = base {
                definitions.entry(v.0).or_default();
            }
        }
        for inst in func.blocks.iter().flat_map(|block| &block.instructions) {
            if let Some(dest) = inst.dest()
                && let Some(count) = definitions.get_mut(&dest.0)
            {
                *count += 1;
            }
            if let Instruction::InlineAsm { outputs, .. } = inst {
                for (_, value, _) in outputs {
                    if let Some(count) = definitions.get_mut(&value.0) {
                        *count += 1;
                    }
                }
            }
        }
        heads.retain(|id, base| {
            definitions.get(id) == Some(&1)
                && match base {
                    Operand::Value(v) => definitions.get(&v.0).is_some_and(|&n| n <= 1),
                    Operand::Const(_) => true,
                }
        });
    }
    if candidates.is_empty() && unused.is_empty() && heads.is_empty() {
        return (candidates, unused, FxHashSet::default());
    }
    for block in &func.blocks {
        for inst in &block.instructions {
            let accepted = match inst {
                Instruction::Cmp {
                    op: crate::ir::reexports::IrCmpOp::Eq | crate::ir::reexports::IrCmpOp::Ne,
                    lhs,
                    rhs,
                    ty,
                    ..
                } if ty.is_integer() => {
                    if facts.integer(*rhs) == Some(0) {
                        Some(*lhs)
                    } else if facts.integer(*lhs) == Some(0) {
                        Some(*rhs)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            inst.for_each_used_value(|id| {
                unused.remove(&id);
                if accepted != Some(Operand::Value(Value(id))) {
                    candidates.remove(&id);
                }
                if let Some(&base) = heads.get(&id) {
                    let observed = matches!(inst, Instruction::Cmp {
                        op: crate::ir::reexports::IrCmpOp::Eq | crate::ir::reexports::IrCmpOp::Ne,
                        lhs, rhs, ty, ..
                    } if (*ty == IrType::Ptr || (ty.is_integer() && ty.size() == size_ty.size()))
                        && ((*lhs == Operand::Value(Value(id)) && facts.copy(*rhs) == base)
                        || (*rhs == Operand::Value(Value(id)) && facts.copy(*lhs) == base)));
                    if !observed {
                        heads.remove(&id);
                    }
                }
            });
        }
        block.terminator.for_each_used_value(|id| {
            candidates.remove(&id);
            unused.remove(&id);
            heads.remove(&id);
        });
    }
    (candidates, unused, heads.into_keys().collect())
}

pub(crate) fn run(
    module: &mut IrModule,
    target: Target,
    optimize_for_size: bool,
    x86_isa: X86Isa,
) -> usize {
    let size_ty = if target.is_32bit() {
        IrType::U32
    } else {
        IrType::U64
    };
    let candidate_function = |func: &IrFunction| {
        !func.is_declaration && func.blocks.iter().flat_map(|b| &b.instructions).any(|i| {
            matches!(i, Instruction::Call { func, info } if info.assume_library && known_callee(func))
        })
    };
    // Do not decode a translation unit's literals when it has no applicable
    // library call. This is the common case in compiler-work control TUs.
    if !module.functions.iter().any(candidate_function) {
        return 0;
    }
    let mut labels = FxHashMap::default();
    let mut literals = Vec::new();
    for (label, text) in &module.string_literals {
        // One C execution byte per Rust char, NOT the UTF-8 encoding.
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
        if !candidate_function(func) {
            continue;
        }
        let facts = Facts::new(
            func,
            &labels,
            &literals,
            if target.is_32bit() { 4 } else { 8 },
        );
        let (zero_only, unused, head_only) = observations(func, &facts, size_ty);
        let function_isa = if target == Target::X86_64 {
            x86_isa.with_target_features(&func.target_features)
        } else {
            X86Isa::NONE
        };
        let config = rewrite::Config {
            target,
            size_ty,
            policy: func.pass_policy.builtins,
            optimize_for_size,
            x86_simd: function_isa.simd,
            x86_avx2: function_isa.ymm,
            allow_null_guard: !optimize_for_size
                && matches!(target, Target::X86_64 | Target::I686)
                && guard::splittable(func),
        };
        // Cross-check the cached allocator, all ordinary/asm definitions and
        // every use, including terminators. max_value_id trusts the cache.
        let mut next = func.sound_next_value_id();
        if next == u32::MAX {
            continue;
        }
        let mut next_label = func.next_label.max(
            func.blocks
                .iter()
                .map(|b| b.label.0)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        );
        let initial_label = next_label;
        // Bound CFG growth and whole-function PHI updates. Existing cold
        // fallback calls count too, so a second invocation cannot reset it.
        let mut guarded = func
            .blocks
            .iter()
            .flat_map(|b| &b.instructions)
            .filter(|i| {
                matches!(i, Instruction::Call { func, info }
                if func == "memchr" && info.cold && !info.assume_library)
            })
            .count();
        let mut decisions = Vec::new();
        let mut source_predicates = FxHashSet::default();
        for (bi, block) in func.blocks.iter().enumerate() {
            for (ii, inst) in block.instructions.iter().enumerate() {
                let Instruction::Call { func: name, info } = inst else {
                    continue;
                };
                if !info.assume_library
                    || !known_callee(name)
                    || info.calling_convention != Default::default()
                    || info.is_fastcall
                    || info.regparm.is_some()
                {
                    continue;
                }
                let simple = fold_search(name, info, &facts, size_ty)
                    .or_else(|| fold_length(name, info, &facts, size_ty))
                    .or_else(|| fold_compare(name, info, &facts, size_ty))
                    .or_else(|| fold_no_write(name, info, &facts, size_ty));
                let decision = if let Some(inst) = simple {
                    Some(rewrite::Rewrite {
                        insts: vec![inst],
                        next_value: next,
                        source_predicate: false,
                        null_guard: None,
                        x86_required: 0,
                    })
                } else {
                    rewrite::fold(
                        name,
                        info,
                        &facts,
                        &config,
                        info.dest.is_some_and(|v| zero_only.contains(&v.0)),
                        info.dest.is_some_and(|v| head_only.contains(&v.0)),
                        next,
                        info.dest.is_none_or(|v| unused.contains(&v.0)),
                    )
                };
                if let Some(decision) = decision {
                    let labels = if decision.null_guard.is_some() {
                        if guarded >= 4 {
                            continue;
                        }
                        let Some(after) = next_label.checked_add(3) else {
                            continue;
                        };
                        let labels = Some(next_label);
                        next_label = after;
                        guarded += 1;
                        labels
                    } else {
                        None
                    };
                    next = decision.next_value;
                    if decision.source_predicate {
                        if let Some(dest) = info.dest {
                            source_predicates.insert(dest);
                        }
                    }
                    decisions.push((bi, ii, decision, labels));
                    total += 1;
                }
            }
        }
        func.next_value_id = next;
        // Snapshot proofs cannot see a partially rewritten function; reverse
        // edits preserve instruction indices and BasicBlock owns span/inline
        // provenance updates, including removal and one-to-many expansion.
        for (bi, ii, decision, labels) in decisions.into_iter().rev() {
            func.x86_isa_needs.relied |= decision.x86_required;
            if let (Some(guard), Some(labels)) = (decision.null_guard, labels) {
                guard::apply(func, bi, ii, decision.insts, guard, labels);
            } else {
                func.blocks[bi].splice_inst(ii, decision.insts);
            }
        }
        if next_label != initial_label {
            func.next_label = next_label;
        }
        rewrite_source_observations(func, &source_predicates);
    }
    total
}

/// A proven-literal or explicitly guarded source-only memchr result carries
/// a boolean, not a synthetic pointer. The all-uses proof permits ONLY these readers;
/// rewriting them together removes the select/compare dependency chain without
/// needing general nonnull or pointer-flow analysis. This one sweep is linear
/// in the function, never one rescan per rewritten call.
fn rewrite_source_observations(func: &mut IrFunction, predicates: &FxHashSet<Value>) {
    if predicates.is_empty() {
        return;
    }
    for inst in func
        .blocks
        .iter_mut()
        .flat_map(|block| &mut block.instructions)
    {
        let Instruction::Cmp {
            dest, op, lhs, rhs, ..
        } = inst
        else {
            continue;
        };
        let predicate = [*lhs, *rhs].into_iter().find_map(|operand| match operand {
            Operand::Value(v) if predicates.contains(&v) => Some(v),
            _ => None,
        });
        let Some(predicate) = predicate else { continue };
        *inst = match op {
            crate::ir::reexports::IrCmpOp::Eq => Instruction::Copy {
                dest: *dest,
                src: Operand::Value(predicate),
            },
            crate::ir::reexports::IrCmpOp::Ne => Instruction::Cmp {
                dest: *dest,
                op: crate::ir::reexports::IrCmpOp::Eq,
                lhs: Operand::Value(predicate),
                rhs: Operand::Const(IrConst::I32(0)),
                ty: IrType::I32,
            },
            _ => continue,
        };
    }
}

#[cfg(test)]
#[path = "library_fold_tests.rs"]
mod tests;
