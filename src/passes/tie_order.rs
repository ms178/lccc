//! Which operand of a commutative operation its result takes the place of.
//!
//! x86 computes `d = a + b` as `d = a; d += b`: the result overwrites one of
//! the operands.  When that operand's register is free to be overwritten --
//! the operand is not read again -- the copy disappears and the instruction
//! works in place.  The backend ties the result to the operand written on
//! the LEFT (`live_range::hint_from_instruction`), and the lowering writes
//! the operands in source order, so whether the copy disappears was decided
//! by which way round the programmer wrote a sum:
//!
//! ```text
//!   double f(double a, double b, double c) { return (a + b * c) * a; }
//!
//!   movaps %xmm1, %xmm3        ; b * c
//!   mulsd  %xmm2, %xmm3
//!   movaps %xmm0, %xmm5        ; a is read again below, so `a + ...`
//!   addsd  %xmm3, %xmm5        ;   cannot overwrite it: a copy
//!   mulsd  %xmm0, %xmm5
//! ```
//!
//! The product is not read again.  Written `b * c + a` the sum overwrites it
//! and the copy is gone; this pass writes it that way.
//!
//! # The rule
//!
//! For a commutative operation `d = l op r` on two values:
//!
//! 1. if `r` dies here and `l` does not, the operands are exchanged --
//!    unless that saves no copy: `l` is an address formed straight into the
//!    result register (`lea`), or `r` is a load, which the operation reads
//!    from memory where it stands;
//! 2. if both die here, and `r` is computed from a value the innermost loop
//!    carries and `l` is not, they are exchanged.
//!
//! The second rule is for recurrences.  In
//!
//! ```text
//!   for (...) s = x[i] * y[i] + s * a;
//! ```
//!
//! both products die at the sum, and the sum is the next `s`: it will live
//! in the register `s` lives in.  `s * a` can be computed in that register
//! in place and the sum can then add the other product to it -- two
//! instructions between two values of `s`, no copy.  Tied to `x[i] * y[i]`
//! instead, the register of `s` has to be vacated first and refilled after:
//!
//! ```text
//!   movaps %xmm3, %xmm6        mulsd  %xmm2, %xmm3
//!   mulsd  %xmm2, %xmm6        addsd  %xmm4, %xmm3
//!   movaps %xmm4, %xmm3
//!   addsd  %xmm6, %xmm3
//! ```
//!
//! (left: before; right: now, and what GCC 16.2 emits.)  The first copy is
//! on the recurrence; where the core does not eliminate it at rename it is a
//! cycle per iteration (Ice Lake: 2.51 against 2.39 ns for this loop).
//!
//! "Dies here" is SSA liveness for the one value ([`Reads::read_after_block`]):
//! this instruction is its last read in the block, no phi reads it on an
//! edge out of the block, and no read is reachable from the block's
//! successors without passing through the block that defines it.  The last
//! clause is what lets a carried value die at its last read in the loop body
//! although the code after the loop reads "it" too: that is the next one.
//!
//! # Where it runs, and on what
//!
//! Where the result of an operation is tied to an operand: x86.
//!
//! * Scalar SSE floating point without AVX, on x86-64.  With AVX every
//!   scalar operation names its destination, nothing is tied, and the pass
//!   leaves floating point alone (an exchange could only move a load off the
//!   side that reads memory for free).
//! * Integer `Mul`, `And`, `Or`, `Xor` on x86-64 and IA-32; integer `Add`
//!   on IA-32 only.  On x86-64 `lea` adds two registers into a third, and
//!   the backend folds a constant or a scaled index of the left operand
//!   into it (`leaq 1(%rdx,%r10), %r8`): the order there is not this pass's
//!   to change.
//!
//! Measured over the 1,631 programs of the regression corpus at `-O2`
//! (instructions in the assembly, the pass off against on): x86-64, 64
//! files change, 57 shorter, 7 longer, 511 fewer in all; IA-32, 14 files,
//! all shorter, 403 fewer.  The seven are one to four instructions each,
//! where the allocator's rotation lands a value outside the register its
//! consumer wanted; none is a loop body.  Without the exclusions above the
//! same run had 53 files longer.
//!
//! # What it cannot break
//!
//! The pass exchanges the two operands of `Add`, `Mul`, `And`, `Or` and
//! `Xor` and does nothing else.  For integers that is the same value.  For
//! floating point it is the same value too -- IEEE 754 addition and
//! multiplication are commutative in every rounding mode and raise the same
//! flags either way -- with one exception C does not define: when both
//! operands are NaNs, x86 returns the payload of the first.  GCC and Clang
//! exchange operands on the same grounds, and so did this backend already,
//! whenever the result's register happened to hold the right operand
//! (`emit_float_binop_into_reg`, `dest_holds_rhs`).
//!
//! The analysis only decides *whether* to exchange, so a wrong answer -- an
//! irreducible cycle the liveness search stops short of, a search that gives
//! up -- costs a copy and nothing else.
//!
//! Pass name for `CCC_DISABLE_PASSES`: `tieorder`.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::ir::analysis;
use crate::ir::reexports::{BlockId, Instruction, IrBinOp, IrFunction, Operand};
use crate::passes::loop_analysis;
use crate::passes::reassoc_latency::{recurrent_phis, tainted_values};

/// Types whose two-operand instructions tie the result to an operand: the
/// scalar integers a general register holds and the two SSE scalar floats.
/// (128-bit integers are computed in pairs of registers and `long double`
/// on the x87 stack; neither has a tie to choose.)
fn tied_type(ty: IrType) -> bool {
    match ty {
        IrType::F32 | IrType::F64 => true,
        IrType::I128 | IrType::U128 => false,
        _ => ty.is_integer(),
    }
}

/// Which two-operand instructions the target at hand has.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ties {
    /// Scalar floating point is two-operand: SSE without AVX.  (With AVX
    /// every scalar operation names its destination separately and reads a
    /// memory operand on the right for free; there is no tie to choose and
    /// an exchange could only move a load off that side.)
    pub(crate) float: bool,
    /// Integer addition is worth ordering.  On x86-64 it is not: `lea`
    /// adds two registers into a third, and the backend folds a constant
    /// or a scaled index of the LEFT operand into it (`1(%rdx,%r10)`).
    pub(crate) int_add: bool,
}

/// The two operands of a commutative operation this pass may exchange.
fn candidate(inst: &Instruction, ties: Ties) -> Option<(u32, u32)> {
    match inst {
        Instruction::BinOp {
            op,
            lhs: Operand::Value(l),
            rhs: Operand::Value(r),
            ty,
            ..
        } if op.is_commutative() && tied_type(*ty) && l != r => {
            let tied = if ty.is_float() {
                ties.float
            } else {
                *op != IrBinOp::Add || ties.int_add
            };
            tied.then_some((l.0, r.0))
        }
        _ => None,
    }
}

/// Where the values that candidates read are read, for the question "is
/// this the last read?".
struct Reads {
    /// Per value: the blocks that read it, sorted, each once.  A phi reads
    /// its operand on the edge from the predecessor, so a phi's read is
    /// booked to that predecessor and remembered in `at_block_end` as well.
    blocks: FxHashMap<u32, Vec<usize>>,
    /// `(value, block)`: a phi of some successor reads the value when the
    /// block is left, that is, after its last instruction.
    at_block_end: FxHashSet<(u32, usize)>,
    /// The block that defines each value.
    def_block: FxHashMap<u32, usize>,
    /// Values that are formed where they are needed, by one instruction
    /// that names its destination: the address of a local or of a global.
    /// "Copying" such an operand into the result costs nothing -- the `lea`
    /// that forms it writes the result register -- so there is no copy to
    /// save by tying the result to the other operand.
    formed_in_place: FxHashSet<u32>,
    /// Values a `Load` produces.  As the right operand of an operation, a
    /// load that nothing else reads becomes its memory operand.
    loads: FxHashSet<u32>,
}

/// A search for a later read gives up, and answers "may be read again",
/// after this many blocks.  The answer decides an operand order and nothing
/// else, and the values worth an in-place operation are read close by.
const SEARCH_LIMIT: usize = 48;

impl Reads {
    fn of(
        func: &IrFunction,
        wanted: &FxHashSet<u32>,
        label_to_idx: &FxHashMap<BlockId, usize>,
    ) -> Self {
        let mut blocks: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
        let mut at_block_end: FxHashSet<(u32, usize)> = FxHashSet::default();
        let mut def_block: FxHashMap<u32, usize> = FxHashMap::default();
        let mut formed_in_place: FxHashSet<u32> = FxHashSet::default();
        let mut loads: FxHashSet<u32> = FxHashSet::default();
        let book = |blocks: &mut FxHashMap<u32, Vec<usize>>, v: u32, bi: usize| {
            if wanted.contains(&v) {
                let list = blocks.entry(v).or_default();
                if list.last() != Some(&bi) {
                    list.push(bi);
                }
            }
        };
        for (bi, block) in func.blocks.iter().enumerate() {
            for inst in &block.instructions {
                if let Some(d) = inst.dest() {
                    def_block.insert(d.0, bi);
                }
                match inst {
                    Instruction::Phi { incoming, .. } => {
                        for (op, pred) in incoming {
                            let (Operand::Value(v), Some(&pi)) = (op, label_to_idx.get(pred))
                            else {
                                continue;
                            };
                            book(&mut blocks, v.0, pi);
                            if wanted.contains(&v.0) {
                                at_block_end.insert((v.0, pi));
                            }
                        }
                    }
                    Instruction::Alloca { dest, .. } | Instruction::GlobalAddr { dest, .. } => {
                        formed_in_place.insert(dest.0);
                    }
                    Instruction::Load { dest, .. } => {
                        loads.insert(dest.0);
                        inst.for_each_used_value(|v| book(&mut blocks, v, bi));
                    }
                    _ => inst.for_each_used_value(|v| book(&mut blocks, v, bi)),
                }
            }
            block
                .terminator
                .for_each_used_value(|v| book(&mut blocks, v, bi));
        }
        // Sorted and unique, for the search: a value read in a thousand
        // blocks is looked up in ten steps, not a thousand, by each block
        // the search visits.
        for list in blocks.values_mut() {
            list.sort_unstable();
            list.dedup();
        }
        Self {
            blocks,
            at_block_end,
            def_block,
            formed_in_place,
            loads,
        }
    }

    /// Whether `value`, last read in block `bi` by the instruction at hand,
    /// is read again once the block is left.
    ///
    /// SSA liveness for one value: a later read is one reachable from a
    /// successor of `bi` without passing through the block that defines the
    /// value -- entering that block means the value is computed afresh
    /// (by its phi, or by its instruction, which no read of the block
    /// precedes) and what is read after that is the new one.  That is what
    /// makes a carried value die at its last read in the loop body although
    /// the code after the loop reads "it" too.
    fn read_after_block(
        &self,
        value: u32,
        bi: usize,
        succs: &analysis::FlatAdj,
        seen: &mut Vec<usize>,
    ) -> bool {
        if self.at_block_end.contains(&(value, bi)) {
            return true;
        }
        let Some(&def) = self.def_block.get(&value) else {
            // Not defined by an instruction of this function: no claim.
            return true;
        };
        let readers = self.blocks.get(&value).map_or(&[][..], Vec::as_slice);
        // Read where it is defined and nowhere else: `bi` is that block.
        if readers == [def] {
            return false;
        }
        seen.clear();
        let mut stack: Vec<usize> = Vec::new();
        for &s in succs.row(bi) {
            let s = s as usize;
            if s != def && !seen.contains(&s) {
                seen.push(s);
                stack.push(s);
            }
        }
        while let Some(b) = stack.pop() {
            if readers.binary_search(&b).is_ok() {
                return true;
            }
            for &s in succs.row(b) {
                let s = s as usize;
                if s != def && !seen.contains(&s) {
                    if seen.len() == SEARCH_LIMIT {
                        return true;
                    }
                    seen.push(s);
                    stack.push(s);
                }
            }
        }
        false
    }
}

/// Run the pass over one function.  Returns the number of operations whose
/// operands were exchanged.
pub(crate) fn run_function(func: &mut IrFunction, ties: Ties) -> usize {
    let n = func.blocks.len();
    let mut wanted: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Some((l, r)) = candidate(inst, ties) {
                wanted.insert(l);
                wanted.insert(r);
            }
        }
    }
    if wanted.is_empty() {
        return 0;
    }

    let label_to_idx = analysis::build_label_map(func);
    let (preds, succs) = analysis::build_cfg(func, &label_to_idx);
    let reads = Reads::of(func, &wanted, &label_to_idx);

    // Innermost loop of each block (the smallest body containing it), for
    // the second rule.
    let loops = if n > 1 {
        let idom = analysis::compute_dominators(n, &preds, &succs);
        loop_analysis::find_natural_loops(n, &preds, &succs, &idom)
    } else {
        Vec::new()
    };
    let mut innermost: Vec<Option<usize>> = vec![None; n];
    for (li, lp) in loops.iter().enumerate() {
        for &b in &lp.body {
            if innermost[b].is_none_or(|cur| loops[cur].body.len() > lp.body.len()) {
                innermost[b] = Some(li);
            }
        }
    }

    let mut carried_of_loop: FxHashMap<usize, FxHashSet<u32>> = FxHashMap::default();
    let mut exchanged = 0;
    // The index of the last read of each value inside the block at hand
    // (the terminator reads at index `len`; phis read on edges, not here).
    let mut last_read: FxHashMap<u32, usize> = FxHashMap::default();
    let mut seen: Vec<usize> = Vec::new();
    for bi in 0..n {
        if !func.blocks[bi]
            .instructions
            .iter()
            .any(|inst| candidate(inst, ties).is_some())
        {
            continue;
        }
        last_read.clear();
        let len = func.blocks[bi].instructions.len();
        for (i, inst) in func.blocks[bi].instructions.iter().enumerate() {
            if !matches!(inst, Instruction::Phi { .. }) {
                inst.for_each_used_value(|v| {
                    if wanted.contains(&v) {
                        last_read.insert(v, i);
                    }
                });
            }
        }
        func.blocks[bi].terminator.for_each_used_value(|v| {
            if wanted.contains(&v) {
                last_read.insert(v, len);
            }
        });

        let lp = innermost[bi];
        if let Some(li) = lp {
            if !carried_of_loop.contains_key(&li) {
                let seeds = recurrent_phis(func, &loops[li], &reads.def_block, &label_to_idx);
                let carried = tainted_values(func, &loops[li], &seeds);
                carried_of_loop.insert(li, carried);
            }
        }
        let carried = lp.and_then(|li| carried_of_loop.get(&li));

        for i in 0..len {
            let Some((l, r)) = candidate(&func.blocks[bi].instructions[i], ties) else {
                continue;
            };
            let mut dies = |v: u32| {
                last_read.get(&v) == Some(&i) && !reads.read_after_block(v, bi, &succs, &mut seen)
            };
            let exchange = match (dies(l), dies(r)) {
                // The right operand can be overwritten and the left cannot.
                // No copy is saved where the left one is formed straight
                // into the result, or the right one is a load the
                // operation reads from memory.
                (false, true) => !reads.formed_in_place.contains(&l) && !reads.loads.contains(&r),
                // Both can: the one on the recurrence is already in the
                // register the result is headed for.
                (true, true) => carried.is_some_and(|c| c.contains(&r) && !c.contains(&l)),
                _ => false,
            };
            if !exchange {
                continue;
            }
            if let Instruction::BinOp { lhs, rhs, .. } = &mut func.blocks[bi].instructions[i] {
                std::mem::swap(lhs, rhs);
                exchanged += 1;
            }
        }
    }
    exchanged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::reexports::{BasicBlock, IrCmpOp, IrConst, Terminator, Value};

    const F: IrType = IrType::F64;
    const I: IrType = IrType::I64;

    /// x86-64 without AVX: scalar floats are tied, integer addition is not.
    const SSE: Ties = Ties {
        float: true,
        int_add: false,
    };

    fn val(v: u32) -> Operand {
        Operand::Value(Value(v))
    }

    fn bin(dest: u32, op: IrBinOp, lhs: u32, rhs: u32, ty: IrType) -> Instruction {
        Instruction::BinOp {
            dest: Value(dest),
            op,
            lhs: val(lhs),
            rhs: val(rhs),
            ty,
        }
    }

    fn param(dest: u32, idx: usize, ty: IrType) -> Instruction {
        Instruction::ParamRef {
            dest: Value(dest),
            param_idx: idx,
            ty,
        }
    }

    fn block(label: u32, instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    /// One block: three parameters `%1 %2 %3` of type `ty`, then `body`,
    /// then `return ret`.
    fn straight(ty: IrType, body: Vec<Instruction>, ret: u32) -> IrFunction {
        let mut f = IrFunction::new("f".into(), ty, vec![], false);
        let mut instructions = vec![param(1, 0, ty), param(2, 1, ty), param(3, 2, ty)];
        instructions.extend(body);
        f.blocks
            .push(block(0, instructions, Terminator::Return(Some(val(ret)))));
        f.next_value_id = 100;
        f
    }

    /// The loop as the pass meets it, tested at the top:
    ///
    /// ```text
    ///   0: %10 = a (invariant)          -> 1
    ///   1: %1 = phi(%10, carried)       the carried value `s`
    ///      %2 = phi(0, %3)              an induction variable
    ///      if %2 < 100                  -> 2, else -> 3
    ///   2: %3 = %2 + 1; %4 = (double)%2; body      -> 1
    ///   3: return %1
    /// ```
    fn loop_with(body: Vec<Instruction>, carried: u32) -> IrFunction {
        let mut f = IrFunction::new("f".into(), F, vec![], false);
        let entry = vec![param(10, 0, F)];
        let header = vec![
            Instruction::Phi {
                dest: Value(1),
                ty: F,
                incoming: vec![(val(10), BlockId(0)), (val(carried), BlockId(2))],
            },
            Instruction::Phi {
                dest: Value(2),
                ty: I,
                incoming: vec![
                    (Operand::Const(IrConst::I64(0)), BlockId(0)),
                    (val(3), BlockId(2)),
                ],
            },
            Instruction::Cmp {
                dest: Value(9),
                op: IrCmpOp::Slt,
                lhs: val(2),
                rhs: Operand::Const(IrConst::I64(100)),
                ty: I,
            },
        ];
        let mut looped = vec![
            Instruction::BinOp {
                dest: Value(3),
                op: IrBinOp::Add,
                lhs: val(2),
                rhs: Operand::Const(IrConst::I64(1)),
                ty: I,
            },
            Instruction::Cast {
                dest: Value(4),
                src: val(2),
                from_ty: I,
                to_ty: F,
            },
        ];
        looped.extend(body);
        f.blocks
            .push(block(0, entry, Terminator::Branch(BlockId(1))));
        f.blocks.push(block(
            1,
            header,
            Terminator::CondBranch {
                cond: val(9),
                true_label: BlockId(2),
                false_label: BlockId(3),
            },
        ));
        f.blocks
            .push(block(2, looped, Terminator::Branch(BlockId(1))));
        f.blocks
            .push(block(3, Vec::new(), Terminator::Return(Some(val(1)))));
        f.next_value_id = 100;
        f
    }

    /// `(lhs, rhs)` of the operation that defines `dest`.
    fn operands(f: &IrFunction, dest: u32) -> (u32, u32) {
        for b in &f.blocks {
            for inst in &b.instructions {
                if let Instruction::BinOp {
                    dest: d,
                    lhs: Operand::Value(l),
                    rhs: Operand::Value(r),
                    ..
                } = inst
                {
                    if d.0 == dest {
                        return (l.0, r.0);
                    }
                }
            }
        }
        panic!("no operation defines %{dest}");
    }

    #[test]
    fn the_operand_that_dies_goes_left() {
        // (a + b * c) * a: the product dies at the sum, `a` is read again.
        let body = vec![
            bin(20, IrBinOp::Mul, 2, 3, F),
            bin(21, IrBinOp::Add, 1, 20, F),
            bin(22, IrBinOp::Mul, 21, 1, F),
        ];
        let mut f = straight(F, body, 22);
        assert_eq!(run_function(&mut f, SSE), 1);
        assert_eq!(operands(&f, 21), (20, 1));
        // `b * c` and the last product: both operands die, no loop.
        assert_eq!(operands(&f, 20), (2, 3));
        assert_eq!(operands(&f, 22), (21, 1));
        // And it is where it should be now.
        assert_eq!(run_function(&mut f, SSE), 0);
    }

    #[test]
    fn an_operand_read_by_the_terminator_or_later_in_the_block_does_not_die() {
        // `a` is returned, `t` is read by the next instruction: neither side
        // of the sum dies, nothing to choose.
        let body = vec![
            bin(20, IrBinOp::Mul, 2, 3, F),
            bin(21, IrBinOp::Add, 1, 20, F),
            bin(22, IrBinOp::Mul, 21, 20, F),
            bin(23, IrBinOp::Add, 22, 1, F),
        ];
        let mut f = straight(F, body, 1);
        assert_eq!(run_function(&mut f, SSE), 0);
        assert_eq!(operands(&f, 21), (1, 20));
    }

    #[test]
    fn integers_are_tied_too_but_addition_only_where_the_target_says() {
        // (a | (b & c)) ^ a, and (a + (b & c)) ^ a.
        let or = |op| {
            vec![
                bin(20, IrBinOp::And, 2, 3, I),
                bin(21, op, 1, 20, I),
                bin(22, IrBinOp::Xor, 21, 1, I),
            ]
        };
        let mut f = straight(I, or(IrBinOp::Or), 22);
        assert_eq!(run_function(&mut f, SSE), 1);
        assert_eq!(operands(&f, 21), (20, 1));

        // x86-64 adds with `lea`: left alone.
        let mut f = straight(I, or(IrBinOp::Add), 22);
        assert_eq!(run_function(&mut f, SSE), 0);
        assert_eq!(operands(&f, 21), (1, 20));
        // IA-32 does not.
        let ia32 = Ties {
            float: false,
            int_add: true,
        };
        assert_eq!(run_function(&mut f, ia32), 1);
        assert_eq!(operands(&f, 21), (20, 1));
    }

    #[test]
    fn floating_point_is_left_alone_where_nothing_is_tied() {
        let body = vec![
            bin(20, IrBinOp::Mul, 2, 3, F),
            bin(21, IrBinOp::Add, 1, 20, F),
            bin(22, IrBinOp::Mul, 21, 1, F),
        ];
        let mut f = straight(F, body, 22);
        let avx = Ties {
            float: false,
            int_add: false,
        };
        assert_eq!(run_function(&mut f, avx), 0);
        assert_eq!(operands(&f, 21), (1, 20));
    }

    #[test]
    fn subtraction_wide_integers_and_a_square_are_not_candidates() {
        let body = vec![
            bin(20, IrBinOp::Mul, 2, 3, I),
            bin(21, IrBinOp::Sub, 1, 20, I),
            bin(22, IrBinOp::Mul, 21, 21, I),
            bin(23, IrBinOp::Xor, 22, 1, I),
        ];
        let mut f = straight(I, body, 23);
        assert_eq!(run_function(&mut f, SSE), 0);

        let wide = IrType::I128;
        let body = vec![
            bin(20, IrBinOp::Mul, 2, 3, wide),
            bin(21, IrBinOp::Or, 1, 20, wide),
            bin(22, IrBinOp::Xor, 21, 1, wide),
        ];
        let mut f = straight(wide, body, 22);
        assert_eq!(run_function(&mut f, SSE), 0);
        assert_eq!(operands(&f, 21), (1, 20));
    }

    #[test]
    fn an_address_formed_in_place_keeps_the_tie() {
        // `&local ^ t`, the address read again: `lea` forms it straight
        // into the result, so tying the result to `t` instead saves nothing
        // and costs a scratch register.
        let body = vec![
            Instruction::Alloca {
                dest: Value(19),
                ty: I,
                size: 8,
                align: 0,
                volatile: false,
                semantic_volatile: false,
            },
            bin(20, IrBinOp::And, 2, 3, I),
            bin(21, IrBinOp::Xor, 19, 20, I),
            bin(22, IrBinOp::Or, 21, 19, I),
        ];
        let mut f = straight(I, body, 22);
        assert_eq!(run_function(&mut f, SSE), 0);
        assert_eq!(operands(&f, 21), (19, 20));
    }

    #[test]
    fn a_load_on_the_right_stays_there() {
        // a * *p, `a` read again: the load is the memory operand of the
        // multiply where it stands.
        let body = vec![
            Instruction::Load {
                dest: Value(20),
                ptr: Value(3),
                ty: F,
                seg_override: crate::common::types::AddressSpace::Default,
                volatile: false,
            },
            bin(21, IrBinOp::Mul, 1, 20, F),
            bin(22, IrBinOp::Add, 21, 1, F),
        ];
        let mut f = straight(F, body, 22);
        assert_eq!(run_function(&mut f, SSE), 0);
        assert_eq!(operands(&f, 21), (1, 20));
    }

    #[test]
    fn the_carried_operand_goes_left_when_both_die() {
        // s' = i * i + s * a, both products dying at the sum.
        let body = vec![
            bin(20, IrBinOp::Mul, 4, 4, F),
            bin(21, IrBinOp::Mul, 1, 10, F),
            bin(22, IrBinOp::Add, 20, 21, F),
        ];
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f, SSE), 1);
        assert_eq!(operands(&f, 22), (21, 20));
        assert_eq!(run_function(&mut f, SSE), 0);
    }

    #[test]
    fn a_carried_value_dies_at_its_last_read_in_the_loop() {
        // s' = a * s + i: `a` is read on every trip, `s` is not read again
        // before its phi makes the next one -- although block 3 returns
        // `%1` too.  The multiply is tied to `s`, and the sum to the
        // product on the recurrence.
        let body = vec![
            bin(21, IrBinOp::Mul, 10, 1, F),
            bin(22, IrBinOp::Add, 4, 21, F),
        ];
        let mut f = loop_with(body, 22);
        assert_eq!(run_function(&mut f, SSE), 2);
        assert_eq!(operands(&f, 21), (1, 10));
        assert_eq!(operands(&f, 22), (21, 4));
    }

    #[test]
    fn two_carried_operands_or_none_stay() {
        // s' = s * a + s * i: both on the recurrence, `s` read twice.
        let body = vec![
            bin(20, IrBinOp::Mul, 1, 10, F),
            bin(21, IrBinOp::Mul, 1, 4, F),
            bin(22, IrBinOp::Add, 20, 21, F),
        ];
        let mut f = loop_with(body, 22);
        // `s * a`: `a` lives, and `s` is read again by the next product.
        // `s * i`: `s` dies there and so does `i`; both products die at
        // the sum and both are carried.
        assert_eq!(run_function(&mut f, SSE), 0);
        assert_eq!(operands(&f, 22), (20, 21));
    }

    #[test]
    fn a_value_a_phi_reads_on_the_way_out_does_not_die() {
        // Fibonacci: t = b + a; a' = b; b' = t.  `b` is read by the phi of
        // `a` when the block is left, `a` is not read again: the sum is
        // tied to `a`.
        let mut f = IrFunction::new("f".into(), I, vec![], false);
        let entry = vec![param(10, 0, I), param(11, 1, I)];
        let header = vec![
            Instruction::Phi {
                dest: Value(1),
                ty: I,
                incoming: vec![(val(10), BlockId(0)), (val(2), BlockId(2))],
            },
            Instruction::Phi {
                dest: Value(2),
                ty: I,
                incoming: vec![(val(11), BlockId(0)), (val(20), BlockId(2))],
            },
            Instruction::Cmp {
                dest: Value(9),
                op: IrCmpOp::Slt,
                lhs: val(2),
                rhs: Operand::Const(IrConst::I64(1000)),
                ty: I,
            },
        ];
        let body = vec![bin(20, IrBinOp::Xor, 2, 1, I)];
        f.blocks
            .push(block(0, entry, Terminator::Branch(BlockId(1))));
        f.blocks.push(block(
            1,
            header,
            Terminator::CondBranch {
                cond: val(9),
                true_label: BlockId(2),
                false_label: BlockId(3),
            },
        ));
        f.blocks
            .push(block(2, body, Terminator::Branch(BlockId(1))));
        f.blocks
            .push(block(3, Vec::new(), Terminator::Return(Some(val(2)))));
        f.next_value_id = 100;
        assert_eq!(run_function(&mut f, SSE), 1);
        assert_eq!(operands(&f, 20), (1, 2));
    }

    #[test]
    fn a_value_read_in_a_later_block_does_not_die() {
        // Block 0 computes t and a | t; block 1 reads t again.
        let mut f = IrFunction::new("f".into(), I, vec![], false);
        let first = vec![
            param(1, 0, I),
            param(2, 1, I),
            bin(20, IrBinOp::And, 2, 2 + 1, I),
            bin(21, IrBinOp::Or, 1, 20, I),
        ];
        // `%3` is not defined: an operand this function does not define is
        // never claimed to die either.
        let second = vec![
            bin(22, IrBinOp::Xor, 21, 20, I),
            bin(23, IrBinOp::Or, 22, 1, I),
        ];
        f.blocks
            .push(block(0, first, Terminator::Branch(BlockId(1))));
        f.blocks
            .push(block(1, second, Terminator::Return(Some(val(23)))));
        f.next_value_id = 100;
        assert_eq!(run_function(&mut f, SSE), 0);
        assert_eq!(operands(&f, 21), (1, 20));
        // In block 1 both `%21` and `%20` die at the xor, outside a loop.
        assert_eq!(operands(&f, 22), (21, 20));
        // `%22` dies at the last operation, `%1` dies there as well.
        assert_eq!(operands(&f, 23), (22, 1));
    }

    #[test]
    fn a_search_that_gives_up_claims_nothing() {
        // Two arms read `t`; the arm at hand ties `a | t`, where `a` is
        // read again at the far end.  `t` dies in this arm -- the other
        // arm's read is not downstream of it -- and a search of the tail
        // finds that out when the tail is short.  Past the limit the pass
        // has not looked, and does not say.
        let diamond = |tail: usize| {
            let mut f = IrFunction::new("f".into(), I, vec![], false);
            let entry = vec![
                param(1, 0, I),
                param(2, 1, I),
                param(3, 2, I),
                bin(20, IrBinOp::And, 2, 3, I),
            ];
            f.blocks.push(block(
                0,
                entry,
                Terminator::CondBranch {
                    cond: val(3),
                    true_label: BlockId(1),
                    false_label: BlockId(2),
                },
            ));
            f.blocks.push(block(
                1,
                vec![bin(21, IrBinOp::Or, 1, 20, I)],
                Terminator::Branch(BlockId(3)),
            ));
            f.blocks.push(block(
                2,
                vec![bin(22, IrBinOp::Xor, 20, 2, I)],
                Terminator::Branch(BlockId(3)),
            ));
            let last = 3 + tail as u32;
            for label in 3..last {
                f.blocks.push(block(
                    label,
                    Vec::new(),
                    Terminator::Branch(BlockId(label + 1)),
                ));
            }
            f.blocks
                .push(block(last, Vec::new(), Terminator::Return(Some(val(1)))));
            f.next_value_id = 100;
            f
        };
        let mut near = diamond(4);
        assert_eq!(run_function(&mut near, SSE), 1);
        assert_eq!(operands(&near, 21), (20, 1));

        let mut far = diamond(SEARCH_LIMIT + 4);
        assert_eq!(run_function(&mut far, SSE), 0);
        assert_eq!(operands(&far, 21), (1, 20));
    }
}
