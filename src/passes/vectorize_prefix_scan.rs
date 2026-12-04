//! Ordered integer prefix scans, not unordered reductions.
//!
//! For an associative modular dword operation, two lane shifts form the four
//! local prefixes. Combining them with a broadcast of the preceding group's
//! last result preserves EVERY scalar prefix, including overflow and a nonzero
//! seed. The carry remains in a SIMD register across iterations; only the exit
//! extracts a scalar for the untouched original loop and its live-outs.
//!
//! Admission is deliberately structural: one load, one recurrence, one store,
//! a unit-step nonnegative IV, and no other effects or escaping body values.
//! Address arithmetic must be pointer-width (no truncating affine guesses).
//! Equal-width streams use a byte-exact dependence-distance guard; widening
//! streams require disjoint ranges or a static object/restrict proof. All
//! guards precede memory accesses. Plans and allocation budgets are checked
//! before any mutation. Subtraction is seed minus an additive prefix (never a
//! subtraction tree). Floating point and other non-associative folds decline.
use super::*;
use crate::common::source::Span;
use crate::ir::analysis::dominates_idom;

const LANES: i64 = 4;
// Byte-identical guard-only experiments on SSE2 and AVX2 found the
// four-element threshold can lose; two groups amortize setup. AArch64 has
// correctness coverage but no native timing host, so keep its old cutoff.
const MIN_TRIPS_X86: i64 = 8;
const MIN_TRIPS_NEON: i64 = 16;

thread_local! {
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(super) fn set_enabled(enabled: bool) {
    ENABLED.with(|v| v.set(enabled));
}

fn integer(c: &IrConst) -> Option<i64> {
    match c {
        IrConst::I128(v) => i64::try_from(*v).ok(),
        _ => c.to_i64(),
    }
}

fn k(n: i64) -> Operand {
    Operand::Const(IrConst::I64(n))
}

fn iv_const(ty: IrType, n: i64) -> Operand {
    if ty.size() == 4 {
        Operand::Const(IrConst::I32(n as i32))
    } else {
        k(n)
    }
}

fn signed(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::I64)
}

fn int32(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::U32)
}

fn int64(ty: IrType) -> bool {
    matches!(ty, IrType::I64 | IrType::U64)
}

/// One scan indexes unique definitions and uses (including bare pointer and
/// asm fields). The common noncandidate loops never build this table.
struct Facts<'a> {
    defs: FxHashMap<Value, (usize, usize, &'a Instruction)>,
    users: FxHashMap<Value, FxHashSet<usize>>,
}

impl<'a> Facts<'a> {
    fn new(func: &'a IrFunction) -> Option<Self> {
        let mut facts = Self {
            defs: FxHashMap::default(),
            users: FxHashMap::default(),
        };
        let mut labels = FxHashSet::default();
        for (bi, b) in func.blocks.iter().enumerate() {
            if !labels.insert(b.label) {
                return None;
            }
            for (ii, inst) in b.instructions.iter().enumerate() {
                if let Some(d) = inst.dest() {
                    if facts.defs.insert(d, (bi, ii, inst)).is_some() {
                        return None;
                    }
                }
                if let Instruction::InlineAsm { outputs, .. } = inst {
                    for (_, d, _) in outputs {
                        if facts.defs.insert(*d, (bi, ii, inst)).is_some() {
                            return None;
                        }
                    }
                }
                inst.for_each_used_value(|id| {
                    facts.users.entry(Value(id)).or_default().insert(bi);
                });
            }
            b.terminator.for_each_used_value(|id| {
                facts.users.entry(Value(id)).or_default().insert(bi);
            });
        }
        Some(facts)
    }

    fn invariant(&self, op: &Operand, pre: usize, cfg: &CfgAnalysis) -> bool {
        match op {
            Operand::Const(c) => integer(c).is_some(),
            Operand::Value(v) => self
                .defs
                .get(v)
                .is_some_and(|(bi, _, _)| dominates_idom(&cfg.idom, *bi, pre)),
        }
    }
}

#[derive(Clone)]
struct Stream {
    base: Value,
    /// A loop-local global address is safe to rematerialize, not a load.
    global: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AliasGuard {
    None,
    Distance,
    StoreFirstDistance,
    Ranges,
}

struct Plan {
    header: usize,
    pre: usize,
    iv: Value,
    iv_ty: IrType,
    start: i64,
    min_trips: i64,
    groups: u8,
    limit: Operand,
    acc: Value,
    seed: Operand,
    op: IrBinOp,
    packed: IntrinsicOp,
    exclusive: bool,
    src_ty: IrType,
    src: Stream,
    dst: Stream,
    alias: AliasGuard,
}

/// Exact affine scale, in pointer-width arithmetic. Casts may widen the IV
/// itself, not a narrow calculation which already wrapped before widening.
fn address_scale(
    facts: &Facts<'_>,
    op: &Operand,
    iv: Value,
    iv_ty: IrType,
    body: usize,
    accepted: &mut FxHashSet<Value>,
    depth: u32,
) -> Option<i64> {
    if depth > 8 {
        return None;
    }
    let Operand::Value(v) = op else {
        return None;
    };
    if *v == iv {
        return int64(iv_ty).then_some(1);
    }
    let (bi, _, inst) = *facts.defs.get(v)?;
    if bi != body {
        return None;
    }
    let scale = match inst {
        Instruction::Cast {
            src: Operand::Value(s),
            from_ty,
            to_ty,
            ..
        } if *s == iv && *from_ty == iv_ty && int64(*to_ty) => 1,
        Instruction::Copy { src, .. } => {
            address_scale(facts, src, iv, iv_ty, body, accepted, depth + 1)?
        }
        Instruction::Cast {
            src,
            from_ty,
            to_ty,
            ..
        } if int64(*from_ty) && int64(*to_ty) => {
            address_scale(facts, src, iv, iv_ty, body, accepted, depth + 1)?
        }
        Instruction::BinOp {
            op: IrBinOp::Shl,
            lhs,
            rhs: Operand::Const(c),
            ty,
            ..
        } if int64(*ty) => {
            let shift = integer(c)?;
            if !(0..=3).contains(&shift) {
                return None;
            }
            address_scale(facts, lhs, iv, iv_ty, body, accepted, depth + 1)?
                .checked_mul(1 << shift)?
        }
        Instruction::BinOp {
            op: IrBinOp::Mul,
            lhs,
            rhs,
            ty,
            ..
        } if int64(*ty) => {
            let (arg, c) = match (lhs, rhs) {
                (a, Operand::Const(c)) | (Operand::Const(c), a) => (a, integer(c)?),
                _ => return None,
            };
            if !(1..=4).contains(&c) {
                return None;
            }
            address_scale(facts, arg, iv, iv_ty, body, accepted, depth + 1)?.checked_mul(c)?
        }
        Instruction::BinOp {
            op: IrBinOp::Add,
            lhs,
            rhs,
            ty,
            ..
        } if int64(*ty) => {
            address_scale(facts, lhs, iv, iv_ty, body, accepted, depth + 1)?.checked_add(
                address_scale(facts, rhs, iv, iv_ty, body, accepted, depth + 1)?,
            )?
        }
        _ => return None,
    };
    accepted.insert(*v);
    Some(scale)
}

#[expect(clippy::too_many_arguments)]
fn stream(
    facts: &Facts<'_>,
    ptr: Value,
    bytes: i64,
    iv: Value,
    iv_ty: IrType,
    body: usize,
    pre: usize,
    cfg: &CfgAnalysis,
    accepted: &mut FxHashSet<Value>,
) -> Option<Stream> {
    let (bi, _, inst) = *facts.defs.get(&ptr)?;
    let Instruction::GetElementPtr {
        base,
        offset,
        ty: IrType::Ptr,
        ..
    } = inst
    else {
        return None;
    };
    if bi != body || address_scale(facts, offset, iv, iv_ty, body, accepted, 0)? != bytes {
        return None;
    }
    accepted.insert(ptr);
    let global = if facts.invariant(&Operand::Value(*base), pre, cfg) {
        None
    } else {
        let (bi, _, inst) = *facts.defs.get(base)?;
        let Instruction::GlobalAddr { name, .. } = inst else {
            return None;
        };
        if bi != body {
            return None;
        }
        accepted.insert(*base);
        Some(name.clone())
    };
    Some(Stream {
        base: *base,
        global,
    })
}

fn phi_edges(
    inst: &Instruction,
    pre: BlockId,
    body: BlockId,
) -> Option<(Value, IrType, Operand, Value)> {
    let Instruction::Phi { dest, ty, incoming } = inst else {
        return None;
    };
    if incoming.len() != 2 {
        return None;
    }
    let init = incoming.iter().find(|(_, b)| *b == pre)?.0.clone();
    let Operand::Value(next) = incoming.iter().find(|(_, b)| *b == body)?.0 else {
        return None;
    };
    Some((*dest, *ty, init, next))
}

fn analyze(
    func: &IrFunction,
    lp: &loop_analysis::NaturalLoop,
    cfg: &CfgAnalysis,
    symbols: &ModuleSymbolFacts,
    min_trips: i64,
) -> Option<Plan> {
    if lp.body.len() != 2 {
        return None;
    }
    let h = lp.header;
    let header = func.blocks.get(h)?;
    let [
        p0,
        p1,
        Instruction::Cmp {
            dest: cmp,
            op: cmp_op,
            lhs: Operand::Value(iv),
            rhs: limit,
            ty: iv_ty,
        },
    ] = header.instructions.as_slice()
    else {
        return None;
    };
    if !matches!(iv_ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64)
        || *cmp_op
            != if signed(*iv_ty) {
                IrCmpOp::Slt
            } else {
                IrCmpOp::Ult
            }
    {
        return None;
    }
    let b = *lp.body.iter().find(|&&i| i != h)?;
    let body = func.blocks.get(b)?;
    if body.instructions.len() > 64 || cfg.preds.row(b) != [h as u32] || cfg.preds.len(h) != 2 {
        return None;
    }
    if !matches!(&header.terminator, Terminator::CondBranch {
        cond: Operand::Value(c), true_label, false_label
    } if *c == *cmp && *true_label == body.label && *false_label != header.label && *false_label != body.label)
        || !matches!(body.terminator, Terminator::Branch(l) if l == header.label)
    {
        return None;
    }
    let pre = *cfg.preds.row(h).iter().find(|&&i| i as usize != b)? as usize;
    let pre_label = func.blocks.get(pre)?.label;
    if lp.body.contains(&pre)
        || !matches!(func.blocks[pre].terminator, Terminator::Branch(l) if l == header.label)
    {
        return None;
    }
    let (iv_phi, acc_phi) = if p0.dest() == Some(*iv) {
        (p0, p1)
    } else {
        (p1, p0)
    };
    let (iv_dest, phi_ty, init, inc) = phi_edges(iv_phi, pre_label, body.label)?;
    if iv_dest != *iv || phi_ty != *iv_ty {
        return None;
    }
    let Operand::Const(start_c) = init else {
        return None;
    };
    let start = integer(&start_c)?;
    let max = match iv_ty {
        IrType::I32 => i64::from(i32::MAX),
        IrType::U32 => i64::from(u32::MAX),
        _ => i64::MAX,
    };
    if start < 0 || start.checked_add(min_trips)? > max {
        return None;
    }
    // Constants must agree with the comparison width; a giant I128 must not
    // become a small loop through truncation by IrConst::to_i64.
    if let Operand::Const(c) = limit {
        let n = integer(c)?;
        if n < start + min_trips || n > max {
            return None;
        }
    }
    let (acc, acc_ty, seed, next_acc) = phi_edges(acc_phi, pre_label, body.label)?;
    if !int32(acc_ty) || acc == *iv {
        return None;
    }
    // Ordinary reductions have no store; reject them before the O(function)
    // def/use index. This keeps the added matcher cheap on non-scan loops.
    if body
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::Load { .. }))
        .count()
        != 1
        || body
            .instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Store { .. }))
            .count()
            != 1
    {
        return None;
    }
    let facts = Facts::new(func)?;
    if !facts.invariant(limit, pre, cfg) || !facts.invariant(&seed, pre, cfg) {
        return None;
    }
    let (ib, _, inc_inst) = *facts.defs.get(&inc)?;
    if ib != b
        || !matches!(inc_inst, Instruction::BinOp {
        op: IrBinOp::Add, lhs: Operand::Value(v), rhs: Operand::Const(c), ty, ..
    } if v == iv && *ty == *iv_ty && integer(c) == Some(1))
    {
        return None;
    }
    let (ab, _, acc_inst) = *facts.defs.get(&next_acc)?;
    let Instruction::BinOp {
        op, lhs, rhs, ty, ..
    } = acc_inst
    else {
        return None;
    };
    if ab != b || *ty != acc_ty {
        return None;
    }
    let packed = match op {
        // A subtractive fold is seed - SUM(inputs), not a reassociated
        // subtraction tree. The carry combine below retains operand order.
        IrBinOp::Add | IrBinOp::Sub => IntrinsicOp::VecAddI32x4,
        IrBinOp::Xor => IntrinsicOp::VecXorI32x4,
        IrBinOp::Or => IntrinsicOp::VecOrI32x4,
        IrBinOp::And => IntrinsicOp::VecAndI32x4,
        _ => return None,
    };
    let source = match (lhs, rhs) {
        (Operand::Value(a), Operand::Value(v)) if *a == acc => *v,
        (Operand::Value(v), Operand::Value(a)) if *a == acc && *op != IrBinOp::Sub => *v,
        _ => return None,
    };
    let mut accepted: FxHashSet<Value> = [inc, next_acc].into_iter().collect();
    let mut load = source;
    // Zero/sign extension from a halfword, or a same-width signedness cast.
    if let Some((
        bi,
        _,
        Instruction::Cast {
            src: Operand::Value(v),
            from_ty,
            to_ty,
            ..
        },
    )) = facts.defs.get(&source)
    {
        if *bi != b
            || *to_ty != acc_ty
            || !matches!(
                from_ty,
                IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
            )
        {
            return None;
        }
        let (_, _, def) = facts.defs.get(v)?;
        if !matches!(def, Instruction::Load { ty, .. } if ty == from_ty) {
            return None;
        }
        accepted.insert(source);
        load = *v;
    }
    let (lb, load_pos, load_inst) = *facts.defs.get(&load)?;
    let Instruction::Load {
        ptr: src_ptr,
        ty: src_ty,
        seg_override: AddressSpace::Default,
        volatile: false,
        ..
    } = load_inst
    else {
        return None;
    };
    if lb != b
        || (!int32(*src_ty) && !matches!(src_ty, IrType::I16 | IrType::U16))
        || (source == load && *src_ty != acc_ty)
    {
        return None;
    }
    accepted.insert(load);
    let stores: Vec<_> = body
        .instructions
        .iter()
        .enumerate()
        .filter(|(_, i)| matches!(i, Instruction::Store { .. }))
        .collect();
    let [
        (
            store_pos,
            Instruction::Store {
                val: Operand::Value(stored),
                ptr: dst_ptr,
                ty: store_ty,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
        ),
    ] = stores.as_slice()
    else {
        return None;
    };
    if *store_ty != acc_ty || (*stored != acc && *stored != next_acc) {
        return None;
    }
    // Moving a store-before-load exclusive scan's load ahead of its store
    // needs a stricter guard: include same-iteration byte overlap. Do not
    // assume the familiar in-place load-before-store scan semantics.
    let store_first = *store_pos < load_pos;
    let exclusive = *stored == acc;
    if store_first && !exclusive {
        return None;
    }
    let src = stream(
        &facts,
        *src_ptr,
        src_ty.size() as i64,
        *iv,
        *iv_ty,
        b,
        pre,
        cfg,
        &mut accepted,
    )?;
    let dst = stream(&facts, *dst_ptr, 4, *iv, *iv_ty, b, pre, cfg, &mut accepted)?;
    for (ii, inst) in body.instructions.iter().enumerate() {
        if ii == *store_pos {
            continue;
        }
        let d = inst.dest()?;
        if !accepted.contains(&d) {
            return None;
        }
        if facts.users.get(&d).is_some_and(|users| {
            users
                .iter()
                .any(|&u| u != b && !(u == h && (d == inc || d == next_acc)))
        }) {
            return None;
        }
    }
    let alias = classify_alias(func, symbols, &src, &dst, src_ty.size(), store_first)?;
    Some(Plan {
        header: h,
        pre,
        iv: *iv,
        iv_ty: *iv_ty,
        start,
        min_trips,
        groups: 1,
        limit: limit.clone(),
        acc,
        seed,
        op: *op,
        packed,
        exclusive,
        src_ty: *src_ty,
        src,
        dst,
        alias,
    })
}

/// Classify order before allocating any vector IR. A same-base, equal-width
/// store-first fold can never pass its guard, so decline it transactionally.
fn classify_alias(
    func: &IrFunction,
    symbols: &ModuleSymbolFacts,
    src: &Stream,
    dst: &Stream,
    source_bytes: usize,
    store_first: bool,
) -> Option<AliasGuard> {
    let in_place = src.base == dst.base && source_bytes == 4;
    if in_place && store_first {
        return None;
    }
    let distinct = proven_object_root(func, src.base)
        .zip(proven_object_root(func, dst.base))
        .is_some_and(|(a, b)| roots_proven_distinct(&a, &b, symbols));
    Some(if distinct || in_place {
        AliasGuard::None
    } else if source_bytes == 4 {
        if store_first {
            AliasGuard::StoreFirstDistance
        } else {
            AliasGuard::Distance
        }
    } else {
        AliasGuard::Ranges
    })
}

struct Builder {
    next: u32,
    insts: Vec<Instruction>,
}
impl Builder {
    fn fresh(&mut self) -> Value {
        let v = Value(self.next);
        self.next += 1;
        v
    }
    fn bin(&mut self, op: IrBinOp, lhs: Operand, rhs: Operand, ty: IrType) -> Value {
        let dest = self.fresh();
        self.insts.push(Instruction::BinOp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        });
        dest
    }
    fn cmp(&mut self, op: IrCmpOp, lhs: Operand, rhs: Operand, ty: IrType) -> Value {
        let dest = self.fresh();
        self.insts.push(Instruction::Cmp {
            dest,
            op,
            lhs,
            rhs,
            ty,
        });
        dest
    }
    fn cast(&mut self, src: Operand, from_ty: IrType, to_ty: IrType) -> Value {
        let dest = self.fresh();
        self.insts.push(Instruction::Cast {
            dest,
            src,
            from_ty,
            to_ty,
        });
        dest
    }
    fn vec(&mut self, op: IntrinsicOp, args: Vec<Operand>) -> Value {
        let dest = self.fresh();
        self.insts.push(Instruction::Intrinsic {
            dest: Some(dest),
            op,
            dest_ptr: None,
            args,
        });
        dest
    }
    /// Lower one physical four-lane group. The caller owns memory order and
    /// loop control; this routine preserves every modular prefix and produces
    /// both the stored vector and the independently named inclusive carry.
    fn scan_values(
        &mut self,
        p: &Plan,
        input: Value,
        carry: Value,
        carry_next: Value,
        and_identity: Option<Value>,
    ) -> Value {
        let mut prefix = input;
        for bytes in [4, 8] {
            let shifted = if p.op == IrBinOp::And {
                // Duplicating an existing prefix instead of identity padding is
                // exact for idempotent AND: [a,a,b,c], then [a,a,a,b].
                self.vec(
                    IntrinsicOp::VecShufdI32x4,
                    vec![
                        Operand::Value(prefix),
                        k(if bytes == 4 { 0x90 } else { 0x40 }),
                    ],
                )
            } else {
                self.vec(
                    IntrinsicOp::VecShlBytesI32x4,
                    vec![Operand::Value(prefix), k(bytes)],
                )
            };
            prefix = self.vec(
                p.packed,
                vec![Operand::Value(prefix), Operand::Value(shifted)],
            );
        }
        let inclusive = if p.op == IrBinOp::Sub {
            self.vec(
                IntrinsicOp::VecSubI32x4,
                vec![Operand::Value(carry), Operand::Value(prefix)],
            )
        } else {
            // Keep the dying prefix first. Destructive SSE2 operations can
            // update it in place without consuming the live carry's home.
            self.vec(
                p.packed,
                vec![Operand::Value(prefix), Operand::Value(carry)],
            )
        };
        self.insts.push(Instruction::Intrinsic {
            dest: Some(carry_next),
            op: IntrinsicOp::VecShufdI32x4,
            dest_ptr: None,
            args: vec![Operand::Value(inclusive), k(255)],
        });
        if p.exclusive && matches!(p.op, IrBinOp::Add | IrBinOp::Sub | IrBinOp::Xor) {
            // Invertible operations can remove the current input from each
            // inclusive prefix. One sub/add/xor replaces a shift PLUS another
            // carry combine. OR/AND have no inverse and need identity padding.
            self.vec(
                match p.op {
                    IrBinOp::Add => IntrinsicOp::VecSubI32x4,
                    IrBinOp::Sub => IntrinsicOp::VecAddI32x4,
                    _ => IntrinsicOp::VecXorI32x4,
                },
                vec![Operand::Value(inclusive), Operand::Value(input)],
            )
        } else if p.exclusive {
            let shifted = self.vec(
                IntrinsicOp::VecShlBytesI32x4,
                vec![Operand::Value(prefix), k(4)],
            );
            let shifted = if let Some(identity) = and_identity {
                self.vec(
                    IntrinsicOp::VecOrI32x4,
                    vec![Operand::Value(shifted), Operand::Value(identity)],
                )
            } else {
                shifted
            };
            self.vec(
                p.packed,
                vec![Operand::Value(shifted), Operand::Value(carry)],
            )
        } else {
            inclusive
        }
    }

    fn block(&mut self, label: BlockId, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label,
            instructions: std::mem::take(&mut self.insts),
            terminator,
            source_spans: vec![],
            source_inline_ids: vec![],
        }
    }
    fn base(&mut self, stream: &Stream) -> Value {
        if let Some(name) = &stream.global {
            let dest = self.fresh();
            self.insts.push(Instruction::GlobalAddr {
                dest,
                name: name.clone(),
            });
            dest
        } else {
            stream.base
        }
    }
}

fn lower(func: &mut IrFunction, p: &Plan) -> Option<()> {
    if !(1..=2).contains(&p.groups) || p.min_trips < LANES * i64::from(p.groups) {
        return None;
    }
    let step = LANES * i64::from(p.groups);
    let next = func.sound_next_value_id();
    // At most 64 value definitions, independent of scalar expression length.
    next.checked_add(64)?;
    let label = func.next_label.max(
        func.blocks
            .iter()
            .map(|b| b.label.0)
            .max()?
            .checked_add(1)?,
    );
    label.checked_add(4)?;
    let [setup, vh, vb, exit] = [0, 1, 2, 3].map(|n| BlockId(label + n));
    let scalar = func.blocks[p.header].label;
    let pre = func.blocks[p.pre].label;
    let mut build = Builder {
        next,
        insts: vec![],
    };
    let big = build.cmp(
        if signed(p.iv_ty) {
            IrCmpOp::Sge
        } else {
            IrCmpOp::Uge
        },
        p.limit.clone(),
        iv_const(p.iv_ty, p.start + p.min_trips),
        p.iv_ty,
    );
    // A 64-bit element count must also fit scaled pointer-width arithmetic.
    // This check costs nothing for 32-bit IVs and forbids guard-size wrap.
    let enter = if p.iv_ty.size() == 8 {
        let fits = build.cmp(IrCmpOp::Ule, p.limit.clone(), k(i64::MAX / 4), IrType::U64);
        build.bin(
            IrBinOp::And,
            Operand::Value(big),
            Operand::Value(fits),
            IrType::I32,
        )
    } else {
        big
    };
    let pre_insts = std::mem::take(&mut build.insts);
    let n = build.cast(p.limit.clone(), p.iv_ty, IrType::U64);
    let count = build.bin(IrBinOp::Sub, Operand::Value(n), k(p.start), IrType::U64);
    let rounded = build.bin(IrBinOp::And, Operand::Value(count), k(-step), IrType::U64);
    let end = build.bin(
        IrBinOp::Add,
        Operand::Value(rounded),
        k(p.start),
        IrType::U64,
    );
    let src = build.base(&p.src);
    let dst = build.base(&p.dst);
    let seed_vec = build.vec(IntrinsicOp::VecBroadcastI32x4, vec![p.seed.clone()]);
    // Exclusive AND cannot use zero identity padding. Materialize exactly
    // [~0,0,0,0] once, with operations supported on both SSE2 and NEON.
    let and_identity = if p.exclusive && p.op == IrBinOp::And {
        let ones = build.vec(IntrinsicOp::VecBroadcastI32x4, vec![k(-1)]);
        let upper = build.vec(
            IntrinsicOp::VecShlBytesI32x4,
            vec![Operand::Value(ones), k(4)],
        );
        Some(build.vec(
            IntrinsicOp::VecXorI32x4,
            vec![Operand::Value(ones), Operand::Value(upper)],
        ))
    } else {
        None
    };
    let mut alias_ok = None;
    if p.alias != AliasGuard::None {
        let s = build.cast(Operand::Value(src), IrType::Ptr, IrType::U64);
        let d = build.cast(Operand::Value(dst), IrType::Ptr, IrType::U64);
        if matches!(
            p.alias,
            AliasGuard::Distance | AliasGuard::StoreFirstDistance
        ) {
            // Load first: reject 1..15 bytes. Store first: also reject the
            // same-iteration interval -3..0, so the complete forbidden range
            // is -3..15. Unsigned modular differences avoid end-pointer wrap.
            // No load moves across a store in a DIFFERENT vector group.
            let distance = build.bin(
                IrBinOp::Sub,
                Operand::Value(d),
                Operand::Value(s),
                IrType::U64,
            );
            let store_first = p.alias == AliasGuard::StoreFirstDistance;
            let adjusted = build.bin(
                IrBinOp::Sub,
                Operand::Value(distance),
                k(if store_first { -3 } else { 1 }),
                IrType::U64,
            );
            alias_ok = Some(build.cmp(
                IrCmpOp::Uge,
                Operand::Value(adjusted),
                k(if store_first { 19 } else { 15 }),
                IrType::U64,
            ));
        } else {
            let s = build.bin(
                IrBinOp::Add,
                Operand::Value(s),
                k(p.start.checked_mul(p.src_ty.size() as i64)?),
                IrType::U64,
            );
            let d = build.bin(
                IrBinOp::Add,
                Operand::Value(d),
                k(p.start.checked_mul(4)?),
                IrType::U64,
            );
            let source_bytes = build.bin(IrBinOp::Shl, Operand::Value(rounded), k(1), IrType::U64);
            let dest_bytes = build.bin(IrBinOp::Shl, Operand::Value(rounded), k(2), IrType::U64);
            // Differences rather than end pointers: no base+length overflow.
            let ds = build.bin(
                IrBinOp::Sub,
                Operand::Value(d),
                Operand::Value(s),
                IrType::U64,
            );
            let sd = build.bin(
                IrBinOp::Sub,
                Operand::Value(s),
                Operand::Value(d),
                IrType::U64,
            );
            let after_s = build.cmp(
                IrCmpOp::Uge,
                Operand::Value(ds),
                Operand::Value(source_bytes),
                IrType::U64,
            );
            let after_d = build.cmp(
                IrCmpOp::Uge,
                Operand::Value(sd),
                Operand::Value(dest_bytes),
                IrType::U64,
            );
            alias_ok = Some(build.bin(
                IrBinOp::And,
                Operand::Value(after_s),
                Operand::Value(after_d),
                IrType::I32,
            ));
        }
    }
    let setup_block = build.block(
        setup,
        if let Some(ok) = alias_ok {
            Terminator::CondBranch {
                cond: Operand::Value(ok),
                true_label: vh,
                false_label: scalar,
            }
        } else {
            Terminator::Branch(vh)
        },
    );
    let viv = build.fresh();
    let vnext = build.fresh();
    let carry = build.fresh();
    let carry_next = build.fresh();
    build.insts.push(Instruction::Phi {
        dest: viv,
        ty: IrType::U64,
        incoming: vec![(k(p.start), setup), (Operand::Value(vnext), vb)],
    });
    build.insts.push(Instruction::Phi {
        dest: carry,
        ty: IrType::I32,
        incoming: vec![
            (Operand::Value(seed_vec), setup),
            (Operand::Value(carry_next), vb),
        ],
    });
    let again = build.cmp(
        IrCmpOp::Ult,
        Operand::Value(viv),
        Operand::Value(end),
        IrType::U64,
    );
    let header_block = build.block(
        vh,
        Terminator::CondBranch {
            cond: Operand::Value(again),
            true_label: vb,
            false_label: exit,
        },
    );
    let src_offset = build.bin(
        IrBinOp::Shl,
        Operand::Value(viv),
        k(if p.src_ty.size() == 2 { 1 } else { 2 }),
        IrType::U64,
    );
    let load_op = match p.src_ty {
        IrType::I16 => IntrinsicOp::VecLoadWidenI16ToI32x4,
        IrType::U16 => IntrinsicOp::VecLoadWidenU16ToI32x4,
        _ => IntrinsicOp::VecLoadI32x4,
    };
    let dst_offset = if p.src_ty.size() == 4 {
        src_offset
    } else {
        build.bin(IrBinOp::Shl, Operand::Value(viv), k(2), IrType::U64)
    };
    let mut incoming = carry;
    // Sequential physical groups, NOT a wider memory schedule. Complete each
    // load/prefix/store before the next load, preserving the 16-byte-distance
    // proof even when a later group reads an earlier group's stored output.
    for group in 0..p.groups {
        let lane_offset = LANES * i64::from(group);
        let input = build.vec(
            load_op,
            vec![
                Operand::Value(src),
                Operand::Value(src_offset),
                k(lane_offset * p.src_ty.size() as i64),
            ],
        );
        let outgoing = if group + 1 == p.groups {
            carry_next
        } else {
            build.fresh()
        };
        let stored = build.scan_values(p, input, incoming, outgoing, and_identity);
        build.insts.push(Instruction::Intrinsic {
            dest: None,
            op: IntrinsicOp::VecStoreI32x4,
            dest_ptr: Some(dst),
            args: vec![
                Operand::Value(stored),
                Operand::Value(dst),
                Operand::Value(dst_offset),
                k(lane_offset * 4),
            ],
        });
        incoming = outgoing;
    }
    build.insts.push(Instruction::BinOp {
        dest: vnext,
        op: IrBinOp::Add,
        lhs: Operand::Value(viv),
        rhs: k(step),
        ty: IrType::U64,
    });
    let body_block = build.block(vb, Terminator::Branch(vh));
    // The carry is a splat on BOTH incoming edges. Lane zero is exact and
    // avoids a needless SSE2 exit shuffle (or SSE4.1 lane extraction).
    let scalar_carry = build.vec(
        IntrinsicOp::VecExtractLaneI32x4,
        vec![Operand::Value(carry), k(0)],
    );
    let scalar_iv = build.cast(Operand::Value(viv), IrType::U64, p.iv_ty);
    let exit_block = build.block(exit, Terminator::Branch(scalar));
    debug_assert!(build.next <= next + 64, "scan allocation budget exceeded");
    // Commit point. Original phis keep the short-trip entry, gain an alias
    // fallback entry if necessary, and receive exact carry/IV on vector exit.
    for inst in &mut func.blocks[p.header].instructions {
        if let Instruction::Phi { dest, incoming, .. } = inst {
            let (initial, resumed) = if *dest == p.iv {
                (iv_const(p.iv_ty, p.start), scalar_iv)
            } else {
                debug_assert_eq!(*dest, p.acc);
                (p.seed.clone(), scalar_carry)
            };
            if alias_ok.is_some() {
                incoming.push((initial, setup));
            }
            incoming.push((Operand::Value(resumed), exit));
        }
    }
    let preheader = &mut func.blocks[p.pre];
    debug_assert_eq!(preheader.label, pre);
    preheader.extend_insts(pre_insts, Span::dummy());
    preheader.terminator = Terminator::CondBranch {
        cond: Operand::Value(enter),
        true_label: setup,
        false_label: scalar,
    };
    func.blocks
        .extend([setup_block, header_block, body_block, exit_block]);
    func.next_value_id = build.next;
    func.next_label = label + 4;
    Some(())
}

pub(super) fn try_transform(
    func: &mut IrFunction,
    lp: &loop_analysis::NaturalLoop,
    cfg: &CfgAnalysis,
    symbols: &ModuleSymbolFacts,
    neon: bool,
    trace: bool,
) -> usize {
    if !ENABLED.with(|v| v.get()) {
        return 0;
    }
    let min_trips = if neon { MIN_TRIPS_NEON } else { MIN_TRIPS_X86 };
    let Some(mut plan) = analyze(func, lp, cfg, symbols, min_trips) else {
        return 0;
    };
    // Local schedule experiments favor two sequential groups over four.
    // Keep NEON's existing schedule without native AArch64 timing evidence.
    plan.groups = if neon { 1 } else { 2 };
    if lower(func, &plan).is_none() {
        return 0;
    }
    if trace {
        lccc::cli::stderr_line(format_args!(
            "[VEC-SCAN] fn={} {:?} {:?} {} prefix, {:?} guard",
            func.name,
            plan.src_ty,
            plan.op,
            if plan.exclusive {
                "exclusive"
            } else {
                "inclusive"
            },
            plan.alias
        ));
    }
    1
}

#[cfg(test)]
#[path = "vectorize_prefix_scan_tests.rs"]
mod tests;
