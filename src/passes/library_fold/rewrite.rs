//! Bounded expansion and policy-checked replacement calls. Every access stays
//! within the original operation's required readable/writable byte range.
use super::*;
use crate::backend::Target;
use crate::common::pass_policy::{BuiltinPolicy, Libcall};
use crate::common::types::AddressSpace;
use crate::ir::reexports::{IrCmpOp, IrUnaryOp};

#[path = "memory.rs"]
mod memory;

pub(super) struct Config {
    pub target: Target,
    pub size_ty: IrType,
    pub policy: BuiltinPolicy,
    pub optimize_for_size: bool,
    pub x86_simd: bool,
    pub x86_avx2: bool,
    pub allow_null_guard: bool,
}

pub(super) struct Rewrite {
    pub insts: Vec<Instruction>,
    pub next_value: u32,
    pub source_predicate: bool,
    pub null_guard: Option<NullGuard>,
    pub x86_required: u64,
}

pub(super) struct NullGuard {
    pub source: Operand,
    pub condition: Value,
    pub dest: Value,
    pub fast: Value,
    pub slow: Value,
    pub fallback: Vec<Instruction>,
}

struct Builder {
    insts: Vec<Instruction>,
    next: u32,
    target: Target,
    size_ty: IrType,
    byte_limit: usize,
    equality_limit: usize,
    terminal_overlap: bool,
    source_predicate: bool,
    null_guard: Option<NullGuard>,
    x86_required: u64,
}

impl Builder {
    fn fresh(&mut self) -> Value {
        let v = Value(self.next);
        self.next += 1;
        v
    }

    fn address(&mut self, base: Value, offset: usize) -> Value {
        if offset == 0 {
            return base;
        }
        let dest = self.fresh();
        self.insts.push(Instruction::GetElementPtr {
            dest,
            base,
            offset: Operand::Const(IrConst::ptr_int(offset as i64)),
            ty: IrType::I8,
        });
        dest
    }

    fn load(&mut self, base: Value, offset: usize, ty: IrType) -> Value {
        let ptr = self.address(base, offset);
        let dest = self.fresh();
        self.insts.push(Instruction::Load {
            dest,
            ptr,
            ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        });
        dest
    }

    fn cast(&mut self, src: Operand, from_ty: IrType, to_ty: IrType) -> Operand {
        if from_ty == to_ty {
            return src;
        }
        let dest = self.fresh();
        self.insts.push(Instruction::Cast {
            dest,
            src,
            from_ty,
            to_ty,
        });
        Operand::Value(dest)
    }

    fn copy_result(&mut self, info: &CallInfo, src: Operand) {
        if let Some(dest) = info.dest {
            self.insts.push(Instruction::Copy { dest, src });
        }
    }

    fn integer_result(&mut self, info: &CallInfo, n: i64) {
        if let Some(dest) = info.dest {
            self.insts.push(constant(dest, n, info.return_type));
        }
    }

    fn pointer_result(&mut self, info: &CallInfo, base: Operand, n: usize) -> Option<()> {
        if let Some(dest) = info.dest {
            self.insts.push(pointer(dest, base, n)?);
        }
        Some(())
    }

    fn byte_result(&mut self, info: &CallInfo, base: Operand, negative: bool) -> Option<()> {
        let Operand::Value(base) = base else {
            return None;
        };
        let byte = self.load(base, 0, IrType::U8);
        let promoted = self.cast(Operand::Value(byte), IrType::U8, info.return_type);
        if negative {
            self.insts.push(Instruction::UnaryOp {
                dest: info.dest?,
                op: IrUnaryOp::Neg,
                src: promoted,
                ty: info.return_type,
            });
        } else {
            self.copy_result(info, promoted);
        }
        Some(())
    }

    fn max_chunk(&self) -> usize {
        // X86 permits unaligned scalar accesses. Use byte operations on the
        // other backends: their target/strict-alignment policy is not a fact
        // this pass owns. No widened access extends past the exact byte count.
        match self.target {
            Target::X86_64 => 8,
            Target::I686 => 4,
            _ => 1,
        }
    }

    fn store_bytes(&mut self, ptr: Operand, bytes: &[u8]) -> Option<()> {
        if bytes.is_empty() {
            return Some(());
        }
        if bytes.len() > self.byte_limit {
            return None;
        }
        let Operand::Value(base) = ptr else {
            return None;
        };
        let mut offset = 0;
        while offset < bytes.len() {
            let count = self.max_chunk().min(bytes.len() - offset);
            let (count, ty) = chunk(count);
            let mut data = [0u8; 8];
            data[..count].copy_from_slice(&bytes[offset..offset + count]);
            let val = Operand::Const(IrConst::I64(i64::from_le_bytes(data)).coerce_to(ty));
            let ptr = self.address(base, offset);
            self.insts.push(Instruction::Store {
                ptr,
                val,
                ty,
                seg_override: AddressSpace::Default,
                volatile: false,
            });
            offset += count;
        }
        Some(())
    }

    fn store_char(
        &mut self,
        ptr: Operand,
        ch: Operand,
        include_char: bool,
        include_nul: bool,
    ) -> Option<()> {
        let Operand::Value(base) = ptr else {
            return None;
        };
        if include_char {
            let val = self.cast(ch, IrType::I32, IrType::U8);
            self.insts.push(Instruction::Store {
                ptr: base,
                val,
                ty: IrType::U8,
                seg_override: AddressSpace::Default,
                volatile: false,
            });
        }
        if include_nul {
            let ptr = self.address(base, usize::from(include_char));
            self.insts.push(Instruction::Store {
                ptr,
                val: Operand::Const(IrConst::I8(0)),
                ty: IrType::U8,
                seg_override: AddressSpace::Default,
                volatile: false,
            });
        }
        Some(())
    }
}

fn chunk(count: usize) -> (usize, IrType) {
    if count >= 8 {
        (8, IrType::U64)
    } else if count >= 4 {
        (4, IrType::U32)
    } else if count >= 2 {
        (2, IrType::U16)
    } else {
        (1, IrType::U8)
    }
}

fn plain_call(
    name: &str,
    dest: Option<Value>,
    args: Vec<Operand>,
    arg_types: Vec<IrType>,
    result: IrType,
) -> Instruction {
    let n = args.len();
    Instruction::Call {
        func: name.into(),
        info: CallInfo {
            calling_convention: Default::default(),
            dest,
            args,
            arg_types,
            return_type: result,
            is_variadic: false,
            num_fixed_args: n,
            struct_arg_sizes: vec![None; n],
            struct_arg_aligns: vec![None; n],
            struct_arg_classes: vec![vec![]; n],
            struct_arg_fp_agg_classes: vec![None; n],
            struct_arg_is_f128_sse: vec![false; n],
            ret_is_f128_sse: false,
            ret_is_vector128: false,
            is_sret: false,
            is_fastcall: false,
            regparm: None,
            is_pure: true,
            is_const: false,
            memory: Default::default(),
            ret_eightbyte_classes: vec![],
            assume_library: true,
            cold: false,
        },
    }
}

fn replacement_call(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    policy: BuiltinPolicy,
) -> Option<()> {
    let a = &info.args;
    match name {
        "strchr" | "strrchr"
            if shape(info, &[IrType::Ptr, IrType::I32], IrType::Ptr)
                && facts.integer(a[1])? as u8 == 0
                && policy.may_synthesize(Libcall::Strlen) =>
        {
            let Operand::Value(base) = a[0] else {
                return None;
            };
            let length = b.fresh();
            b.insts.push(plain_call(
                "strlen",
                Some(length),
                vec![a[0]],
                vec![IrType::Ptr],
                b.size_ty,
            ));
            if let Some(dest) = info.dest {
                b.insts.push(Instruction::GetElementPtr {
                    dest,
                    base,
                    offset: Operand::Value(length),
                    ty: IrType::I8,
                });
            }
        }
        "strpbrk" | "strstr"
            if shape(info, &[IrType::Ptr, IrType::Ptr], IrType::Ptr)
                && policy.may_synthesize(Libcall::Strchr) =>
        {
            let pattern = facts.string(a[1])?;
            if pattern.len() != 1 {
                return None;
            }
            b.insts.push(plain_call(
                "strchr",
                info.dest,
                vec![a[0], Operand::Const(IrConst::I32(i32::from(pattern[0])))],
                vec![IrType::Ptr, IrType::I32],
                IrType::Ptr,
            ));
        }
        "strspn" | "strcspn"
            if shape(info, &[IrType::Ptr, IrType::Ptr], b.size_ty)
                && policy.may_synthesize(Libcall::Strlen) =>
        {
            let valid = if name == "strspn" {
                facts.copy(a[0]) == facts.copy(a[1])
            } else {
                facts.string(a[1]) == Some(&[])
            };
            if !valid {
                return None;
            }
            b.insts.push(plain_call(
                "strlen",
                info.dest,
                vec![a[0]],
                vec![IrType::Ptr],
                b.size_ty,
            ));
        }
        _ => return None,
    }
    Some(())
}

fn reflexive(b: &mut Builder, name: &str, info: &CallInfo, facts: &Facts<'_>) -> Option<()> {
    let result = if name == "strcspn" {
        b.size_ty
    } else {
        IrType::Ptr
    };
    if !matches!(name, "strstr" | "strpbrk" | "strcspn")
        || !shape(info, &[IrType::Ptr, IrType::Ptr], result)
        || facts.copy(info.args[0]) != facts.copy(info.args[1])
    {
        return None;
    }
    match name {
        "strstr" => b.copy_result(info, info.args[0]),
        "strcspn" => b.integer_result(info, 0),
        "strpbrk" => {
            let Operand::Value(base) = info.args[0] else {
                return None;
            };
            let byte = b.load(base, 0, IrType::U8);
            let cond = b.fresh();
            b.insts.push(Instruction::Cmp {
                dest: cond,
                op: IrCmpOp::Ne,
                lhs: Operand::Value(byte),
                rhs: Operand::Const(IrConst::I8(0)),
                ty: IrType::U8,
            });
            b.insts.push(Instruction::Select {
                dest: info.dest?,
                cond: Operand::Value(cond),
                true_val: info.args[0],
                false_val: Operand::Const(IrConst::ptr_int(0)),
                ty: IrType::Ptr,
            });
        }
        _ => return None,
    }
    Some(())
}

fn small_copy(b: &mut Builder, name: &str, info: &CallInfo, facts: &Facts<'_>) -> Option<()> {
    let a = &info.args;
    let bounded = matches!(name, "strncpy" | "stpncpy" | "mempcpy");
    if !bounded && !matches!(name, "strcpy" | "stpcpy") {
        return None;
    }
    let types: &[IrType] = if bounded {
        &[IrType::Ptr, IrType::Ptr, b.size_ty]
    } else {
        &[IrType::Ptr, IrType::Ptr]
    };
    if !shape(info, types, IrType::Ptr) {
        return None;
    }
    if name == "mempcpy" {
        let n = facts.size(a[2])?;
        if n == 0 || n > b.byte_limit {
            return None;
        }
        let (Operand::Value(dest), Operand::Value(src)) = (a[0], a[1]) else {
            return None;
        };
        // The native IR copy has the same non-overlap contract as mempcpy;
        // these tiny lengths never become a new interposable library call.
        b.insts.push(Instruction::Memcpy { dest, src, size: n });
        return b.pointer_result(info, a[0], n);
    }
    let text = facts.string(a[1])?;
    let n = if bounded {
        facts.size(a[2])?
    } else {
        text.len().checked_add(1)?
    };
    if n == 0 || n > b.byte_limit {
        return None;
    }
    let copied = text.len().min(n);
    let mut bytes = vec![0; n];
    bytes[..copied].copy_from_slice(&text[..copied]);
    b.store_bytes(a[0], &bytes)?;
    let end = if name == "stpcpy" || name == "stpncpy" {
        copied
    } else {
        0
    };
    b.pointer_result(info, a[0], end)
}

fn byte_queries(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    zero_only: bool,
) -> Option<()> {
    let a = &info.args;
    if matches!(name, "strlen" | "strnlen") && zero_only {
        let types: &[IrType] = if name == "strlen" {
            &[IrType::Ptr]
        } else {
            &[IrType::Ptr, b.size_ty]
        };
        if !shape(info, types, b.size_ty) || (name == "strnlen" && facts.size(a[1])? == 0) {
            return None;
        }
        return b.byte_result(info, a[0], false);
    }
    if matches!(name, "strcmp" | "strncmp") {
        let types: &[IrType] = if name == "strcmp" {
            &[IrType::Ptr, IrType::Ptr]
        } else {
            &[IrType::Ptr, IrType::Ptr, b.size_ty]
        };
        if !shape(info, types, IrType::I32) || (name == "strncmp" && facts.size(a[2])? == 0) {
            return None;
        }
        // Existing literal strncmp folding deliberately refuses to choose
        // between vendor magnitudes. Only the dynamic byte spelling is
        // expanded here; equal literals were handled by the read-only fold.
        if name == "strncmp" && facts.string(a[0]).is_some() && facts.string(a[1]).is_some() {
            return None;
        }
        if facts.string(a[0]) == Some(&[]) {
            return b.byte_result(info, a[1], true);
        }
        if facts.string(a[1]) == Some(&[]) {
            return b.byte_result(info, a[0], false);
        }
    }
    if matches!(name, "memcmp" | "strncmp" | "bcmp")
        && shape(info, &[IrType::Ptr, IrType::Ptr, b.size_ty], IrType::I32)
        && facts.size(a[2])? == 1
    {
        let (Operand::Value(left), Operand::Value(right)) = (a[0], a[1]) else {
            return None;
        };
        let left = b.load(left, 0, IrType::U8);
        let right = b.load(right, 0, IrType::U8);
        let lhs = b.cast(Operand::Value(left), IrType::U8, IrType::I32);
        let rhs = b.cast(Operand::Value(right), IrType::U8, IrType::I32);
        b.insts.push(Instruction::BinOp {
            dest: info.dest?,
            op: IrBinOp::Sub,
            lhs,
            rhs,
            ty: IrType::I32,
        });
        return Some(());
    }
    if name == "memchr"
        && shape(info, &[IrType::Ptr, IrType::I32, b.size_ty], IrType::Ptr)
        && facts.size(a[2])? == 1
    {
        let Operand::Value(base) = a[0] else {
            return None;
        };
        let byte = b.load(base, 0, IrType::U8);
        let needle = b.cast(a[1], IrType::I32, IrType::U8);
        let cond = b.fresh();
        b.insts.push(Instruction::Cmp {
            dest: cond,
            op: IrCmpOp::Eq,
            lhs: Operand::Value(byte),
            rhs: needle,
            ty: IrType::U8,
        });
        b.insts.push(Instruction::Select {
            dest: info.dest?,
            cond: Operand::Value(cond),
            true_val: a[0],
            false_val: Operand::Const(IrConst::ptr_int(0)),
            ty: IrType::Ptr,
        });
        return Some(());
    }
    None
}

fn equality(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    zero_only: bool,
) -> Option<()> {
    if !zero_only
        || !matches!(name, "memcmp" | "bcmp")
        || !shape(info, &[IrType::Ptr, IrType::Ptr, b.size_ty], IrType::I32)
    {
        return None;
    }
    let n = facts.size(info.args[2])?;
    if !(2..=b.equality_limit).contains(&n) {
        return None;
    }
    let (Operand::Value(left), Operand::Value(right)) = (info.args[0], info.args[1]) else {
        return None;
    };
    let mut offset = 0;
    let mut terms = Vec::new();
    let ty = if b.target == Target::X86_64 {
        IrType::U64
    } else {
        IrType::U32
    };
    while offset < n {
        let (count, load_ty) = if b.terminal_overlap {
            let word = chunk(b.max_chunk().min(n));
            offset = offset.min(n - word.0);
            word
        } else {
            chunk(b.max_chunk().min(n - offset))
        };
        let l = b.load(left, offset, load_ty);
        let r = b.load(right, offset, load_ty);
        let lhs = b.cast(Operand::Value(l), load_ty, ty);
        let rhs = b.cast(Operand::Value(r), load_ty, ty);
        let x = b.fresh();
        b.insts.push(Instruction::BinOp {
            dest: x,
            op: IrBinOp::Xor,
            lhs,
            rhs,
            ty,
        });
        // Outside the measured x86-64 overlap path, reduce as each chunk
        // arrives. Deferring all ORs until after the loads lengthened live
        // ranges and added six spills on i686 (15 bytes: 94 -> 118 code
        // bytes, 7-17% slower). Retain the original interleaved schedule.
        if !b.terminal_overlap
            && let Some(previous) = terms.pop()
        {
            let dest = b.fresh();
            b.insts.push(Instruction::BinOp {
                dest,
                op: IrBinOp::Or,
                lhs: Operand::Value(previous),
                rhs: Operand::Value(x),
                ty,
            });
            terms.push(dest);
        } else {
            terms.push(x);
        }
        offset += count;
    }
    // The measured x86-64 budget has at most four terms. Keep their reduction
    // shallow; other targets already reduced incrementally above.
    while terms.len() > 1 {
        let mut next = Vec::new();
        let step = if b.terminal_overlap { 2 } else { terms.len() };
        for group in terms.chunks(step) {
            let mut acc = group[0];
            for &term in &group[1..] {
                let dest = b.fresh();
                b.insts.push(Instruction::BinOp {
                    dest,
                    op: IrBinOp::Or,
                    lhs: Operand::Value(acc),
                    rhs: Operand::Value(term),
                    ty,
                });
                acc = dest;
            }
            next.push(acc);
        }
        terms = next;
    }
    b.insts.push(Instruction::Cmp {
        dest: info.dest?,
        op: IrCmpOp::Ne,
        lhs: Operand::Value(*terms.first()?),
        rhs: Operand::Const(IrConst::I64(0).coerce_to(ty)),
        ty,
    });
    Some(())
}

fn formatting(b: &mut Builder, name: &str, info: &CallInfo, facts: &Facts<'_>) -> Option<()> {
    let bounded = name == "snprintf";
    if !bounded && name != "sprintf" {
        return None;
    }
    let fixed = if bounded { 3 } else { 2 };
    let a = &info.args;
    if !info.is_variadic
        || !scalar_abi(info)
        || info.return_type != IrType::I32
        || info.num_fixed_args != fixed
        || a.len() != info.arg_types.len()
        || a.len() < fixed
        || info.arg_types[0] != IrType::Ptr
        || info.arg_types[fixed - 1] != IrType::Ptr
        || (bounded && info.arg_types[1] != b.size_ty)
        || info.struct_arg_sizes.iter().any(Option::is_some)
    {
        return None;
    }
    let limit = if bounded {
        facts.size(a[1])?
    } else {
        usize::MAX
    };
    let format = facts.string(a[fixed - 1])?;
    if format == b"%c" {
        if a.len() != fixed + 1 || info.arg_types[fixed] != IrType::I32 {
            return None;
        }
        if limit != 0 {
            b.store_char(a[0], a[fixed], limit > 1, true)?;
        }
        b.integer_result(info, 1);
        return Some(());
    }
    let text = if format == b"%s" {
        if a.len() != fixed + 1 || info.arg_types[fixed] != IrType::Ptr {
            return None;
        }
        facts.string(a[fixed])?
    } else {
        if a.len() != fixed || format.contains(&b'%') {
            return None;
        }
        format
    };
    let length = i32::try_from(text.len()).ok()?;
    if limit != 0 {
        let copied = text.len().min(limit - 1);
        if copied >= b.byte_limit {
            return None;
        }
        let mut bytes = text[..copied].to_vec();
        bytes.push(0);
        b.store_bytes(a[0], &bytes)?;
    }
    b.integer_result(info, i64::from(length));
    Some(())
}

fn no_io(
    b: &mut Builder,
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    unused: bool,
) -> Option<()> {
    if matches!(name, "fread" | "fwrite")
        && shape(
            info,
            &[IrType::Ptr, b.size_ty, b.size_ty, IrType::Ptr],
            b.size_ty,
        )
        && (facts.size(info.args[1]) == Some(0) || facts.size(info.args[2]) == Some(0))
    {
        b.integer_result(info, 0);
        return Some(());
    }
    if name == "free"
        && shape(info, &[IrType::Ptr], IrType::Void)
        && unused
        && facts.integer(info.args[0]) == Some(0)
    {
        return Some(());
    }
    None
}

pub(super) fn fold(
    name: &str,
    info: &CallInfo,
    facts: &Facts<'_>,
    config: &Config,
    zero_only: bool,
    head_only: bool,
    next: u32,
    unused: bool,
) -> Option<Rewrite> {
    // A single fold needs fewer than 128 temporaries. Refuse a broken/stale
    // near-overflow value allocator instead of wrapping into existing IDs.
    if next > u32::MAX - 128 {
        return None;
    }
    let mut b = Builder {
        insts: vec![],
        next,
        target: config.target,
        size_ty: config.size_ty,
        byte_limit: if config.optimize_for_size { 4 } else { 16 },
        equality_limit: if config.optimize_for_size {
            4
        } else if config.target == Target::X86_64 {
            32
        } else {
            16
        },
        terminal_overlap: config.target == Target::X86_64 && !config.optimize_for_size,
        source_predicate: false,
        null_guard: None,
        x86_required: 0,
    };
    // A rejected alternative must not leak its staged instructions into the
    // next one. Each classifier validates all shape/data facts before it emits
    // (except the return-dest lookup, which is checked up front here).
    if info.dest.is_none()
        && !matches!(
            name,
            "free"
                | "fread"
                | "fwrite"
                | "strcpy"
                | "stpcpy"
                | "strncpy"
                | "stpncpy"
                | "mempcpy"
                | "sprintf"
                | "snprintf"
        )
    {
        return None;
    }
    // Build alternatives transactionally. Refusal includes width/policy/budget
    // and must leave both the instruction list and value allocator untouched.
    macro_rules! attempt {
        ($expr:expr) => {
            b.insts.clear();
            b.next = next;
            b.source_predicate = false;
            b.null_guard = None;
            b.x86_required = 0;
            if $expr.is_some() {
                return Some(Rewrite {
                    insts: b.insts,
                    next_value: b.next,
                    source_predicate: b.source_predicate,
                    null_guard: b.null_guard,
                    x86_required: b.x86_required,
                });
            }
        };
    }
    attempt!(reflexive(&mut b, name, info, facts));
    attempt!(small_copy(&mut b, name, info, facts));
    attempt!(byte_queries(&mut b, name, info, facts, zero_only));
    attempt!(memory::vector_equality(
        &mut b, name, info, facts, zero_only, config
    ));
    attempt!(equality(&mut b, name, info, facts, zero_only));
    attempt!(memory::head_observation(
        &mut b, name, info, facts, head_only, config
    ));
    attempt!(memory::ordering(
        &mut b,
        name,
        info,
        facts,
        config.optimize_for_size
    ));
    attempt!(memory::bounded_length(&mut b, name, info, facts));
    attempt!(memory::literal_search(
        &mut b,
        name,
        info,
        facts,
        config.optimize_for_size
    ));
    attempt!(formatting(&mut b, name, info, facts));
    attempt!(no_io(&mut b, name, info, facts, unused));
    attempt!(replacement_call(&mut b, name, info, facts, config.policy));
    None
}
