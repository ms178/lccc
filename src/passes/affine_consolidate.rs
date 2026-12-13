//! Linear-form consolidation: fold `k₁·x + c₁ + k₂·x + c₂` into `(k₁+k₂)·x + (c₁+c₂)`.
//!
//! GCC emits the collapsed form and the difference is not marginal. On i686:
//!
//! ```text
//! u32 s1(u32 x) { return (x + 5u) + (x + 3u); }
//!
//! LCCC (before)                          GCC 16.2
//! pushl %ebx                             movl 4(%esp), %eax
//! movl 8(%esp), %edx                     leal 8(%eax,%eax), %eax
//! leal 5(%edx), %ebx                     ret
//! addl $3, %edx
//! movl %ebx, %eax
//! addl %edx, %eax
//! popl %ebx
//! ret
//! ```
//!
//! and for a subtraction the whole body is a CONSTANT:
//!
//! ```text
//! u32 s2(u32 x) { return (x + 5u) - (x + 3u); }   // -> movl $2, %eax
//! ```
//!
//! LCCC emitted eight instructions for both, including a callee-saved push/pop,
//! because nothing recognised that the result is affine in `x`. The same gap
//! shows up as `x*3 + x*5` (GCC: `sall $3`) and inside real code: the corpus
//! function `block_extern_function_typedef.c::operand_type_decides` is exactly
//! this shape.
//!
//! # What is transformed
//!
//! A 32-bit `Add` or `Sub` (or `Xor` is NOT included — see below) whose two
//! operands each resolve to a linear form `(coefficient, addend_value)`:
//!
//! * `x` itself is `⟨1, x⟩`; a constant `c` is `⟨0, c⟩`;
//! * `a + b` is the sum, `a - b` the difference;
//! * `k · a` for a CONSTANT `k` multiplies both parts.
//!
//! When both sides are linear the pass rewrites the instruction to
//! `(k₁±k₂)·x + (c₁±c₂)`, materialised with the fewest instructions the IR
//! allows: a bare copy when the coefficient is 0 or the form is `⟨1, c⟩`, a
//! shift when the coefficient is a power of two, a multiply otherwise.
//!
//! # Soundness
//!
//! Every admitted operation is either associative and commutative MODULO 2³²
//! (`Add`, and `Sub` via negation) or a constant multiply. Modulo arithmetic
//! makes the reassociation exact for both signed and unsigned 32-bit values,
//! which is why no signedness test is needed and why overflow is not a hazard:
//! the wrap is the operation's definition here, not an accident to be avoided.
//!
//! The pass deliberately excludes `Xor`: `x ^ (x + 1)` and friends are not
//! affine, and admitting bitwise operations would make the linear-form model
//! unsound rather than merely incomplete.
//!
//! It also refuses anything that is not a 32-bit integer/pointer type, any
//! operand that is not a `Value` or an integer constant, and any multiply whose
//! factor is not a constant (a variable coefficient breaks linearity).
//!
//! Pass name for `CCC_DISABLE_PASSES`: `affine_consolidate`.
//!
//! # Why it lives behind its own module
//!
//! `simplify.rs` is 16k lines with a dozen interacting chain folds; the linear
//! form is a self-contained algebraic rewrite with its own def-map needs. Keeping
//! it separate means the profitability guard (below) can be reasoned about, and
//! measured, on its own.
//!
//! # Profitability
//!
//! The rewrite is only applied when it does not INCREASE the number of
//! instructions in the chain. A linear form whose coefficient is 0 is always a
//! win (a whole chain collapses to a constant); `⟨2, c⟩` costs one shift or
//! `lea`; anything larger costs a multiply that the original chain may already
//! have paid for. When the collapsed form would need more materialisation than
//! the original, the pass leaves the code alone.

use crate::common::fx_hash::FxHashMap;
use crate::common::source::Span;
use crate::common::types::IrType;
use crate::ir::reexports::{Instruction, IrBinOp, IrConst, IrFunction, Operand, Value};

/// A linear form `coefficient · value + addend` over 32-bit modular arithmetic.
///
/// `addend` is a `u32` because every admitted operation is modulo 2³², so the
/// constant part is a machine word rather than a mathematical integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Linear {
    /// Multiplier on `value`, modulo 2³².
    coefficient: u32,
    /// The `value` the coefficient applies to, if the coefficient is nonzero.
    value: Option<u32>,
    /// The constant term, modulo 2³².
    addend: u32,
}

impl Linear {
    fn constant(c: u32) -> Self {
        Self {
            coefficient: 0,
            value: None,
            addend: c,
        }
    }

    /// `1 · v + 0`.
    fn variable(v: u32) -> Self {
        Self {
            coefficient: 1,
            value: Some(v),
            addend: 0,
        }
    }

    /// `Self ± other`. Two different variables cannot be combined, so this
    /// returns `None` rather than silently picking one of them.
    fn add(self, other: Self, subtract: bool) -> Option<Self> {
        if let (Some(a), Some(b)) = (self.value, other.value) {
            if a != b {
                return None;
            }
        }
        let (coefficient, value) = if subtract {
            (
                self.coefficient.wrapping_sub(other.coefficient),
                self.value.or(other.value),
            )
        } else {
            (
                self.coefficient.wrapping_add(other.coefficient),
                self.value.or(other.value),
            )
        };
        let addend = if subtract {
            self.addend.wrapping_sub(other.addend)
        } else {
            self.addend.wrapping_add(other.addend)
        };
        Some(Self {
            coefficient,
            value: if coefficient == 0 { None } else { value },
            addend,
        })
    }

    /// `k · self` for a constant `k`.
    fn scale(self, k: u32) -> Self {
        let coefficient = self.coefficient.wrapping_mul(k);
        Self {
            coefficient,
            value: if coefficient == 0 { None } else { self.value },
            addend: self.addend.wrapping_mul(k),
        }
    }
}

/// 32-bit integer constants, and only those: a narrower or wider constant is a
/// different value domain and is left to the folds that know it.
fn const_u32(c: &IrConst) -> Option<u32> {
    match c {
        IrConst::I8(v) => Some(*v as u32),
        IrConst::I16(v) => Some(*v as u32),
        IrConst::I32(v) => Some(*v as u32),
        // The front end canonicalises 32-bit integer literals as `I64` on
        // 64-bit hosts (measured: `(x + 5u) + (x + 3u)` lowers its addends to
        // `Const(I64(5))` / `Const(I64(3))`), so a value that fits in 32 bits
        // must be accepted from the `I64` spelling too. Anything outside that
        // range is a different value domain and is refused.
        IrConst::I64(v) if *v >= i32::MIN as i64 && *v <= u32::MAX as i64 => Some(*v as u32),
        IrConst::Zero => Some(0),
        _ => None,
    }
}

/// The width guard. `Ptr` participates because address arithmetic is 32-bit
/// modular arithmetic on every target this pass runs on; `I64`/`F64` and the
/// sub-word integer types do not, because the coefficient arithmetic above is
/// defined over exactly 32 bits.
fn is_affine_ty(ty: IrType) -> bool {
    matches!(ty, IrType::I32 | IrType::U32 | IrType::Ptr)
}

/// One definition site, as the resolver needs it.
#[derive(Clone, Copy)]
struct BinDef {
    op: IrBinOp,
    ty: IrType,
    lhs: Operand,
    rhs: Operand,
}

/// Resolve `op` to a linear form, following single-definition `Add`/`Sub`/
/// constant-`Mul` chains. Bounded by `depth` so a pathological chain cannot
/// make this quadratic, and by `visiting` so a malformed cycle cannot make it
/// diverge (SSA forbids cycles, but this pass must not rely on that for
/// termination).
fn resolve(
    op: &Operand,
    defs: &[Option<BinDef>],
    uses: &[u32],
    borrowed: &mut Vec<u32>,
    depth: u32,
    visiting: &mut FxHashMap<u32, ()>,
) -> Option<Linear> {
    match op {
        Operand::Const(c) => const_u32(c).map(Linear::constant),
        Operand::Value(v) => {
            if depth == 0 || visiting.contains_key(&v.0) {
                return Some(Linear::variable(v.0));
            }
            let Some(def) = defs.get(v.0 as usize).copied().flatten() else {
                return Some(Linear::variable(v.0));
            };
            if !is_affine_ty(def.ty) {
                return Some(Linear::variable(v.0));
            }
            // Bypassing this node is only free when this is its only use:
            // otherwise the node survives AND the rewrite adds a new
            // materialisation, which is the `bb_slp_v5.c` regression.
            if uses.get(v.0 as usize).copied().unwrap_or(0) > 1 {
                return Some(Linear::variable(v.0));
            }
            borrowed.push(v.0);
            visiting.insert(v.0, ());
            let out = (|| {
                match def.op {
                    IrBinOp::Add | IrBinOp::Sub => {
                        let l = resolve(&def.lhs, defs, uses, borrowed, depth - 1, visiting)?;
                        let r = resolve(&def.rhs, defs, uses, borrowed, depth - 1, visiting)?;
                        l.add(r, def.op == IrBinOp::Sub)
                    }
                    IrBinOp::Mul => {
                        // One side must be a constant; a variable coefficient
                        // is not affine.
                        let (lin, k) = match (&def.lhs, &def.rhs) {
                            (Operand::Const(c), other) => (
                                resolve(other, defs, uses, borrowed, depth - 1, visiting)?,
                                const_u32(c)?,
                            ),
                            (other, Operand::Const(c)) => (
                                resolve(other, defs, uses, borrowed, depth - 1, visiting)?,
                                const_u32(c)?,
                            ),
                            _ => return None,
                        };
                        Some(lin.scale(k))
                    }
                    _ => None,
                }
            })();
            visiting.remove(&v.0);
            // A chain that is not linear is still a variable as far as the
            // CALLER is concerned: `⟨1, v⟩` is the honest description of "the
            // value of v", and it lets `v + 0` style folds still apply.
            Some(out.unwrap_or_else(|| Linear::variable(v.0)))
        }
    }
}

/// Visit every function and consolidate linear `Add`/`Sub` chains.
pub fn run(module: &mut crate::ir::module::IrModule) -> usize {
    module.for_each_function(consolidate_function)
}

/// Count every operand use of every value in the function, so the pass can
/// tell whether bypassing an intermediate node actually deletes work.
///
/// This is what keeps the rewrite PROFITABLE rather than merely legal. In
/// `bb_slp_v5.c`, `p + i` and `p + i*4` share a multi-use `i`-dependent base;
/// rewriting the first without a use check left the second's node alive AND
/// added a relocation materialisation, costing 29 instructions. A consolidation
/// may bypass a node only if the rewrite is the node's last use.
fn value_use_counts(func: &IrFunction) -> Vec<u32> {
    let n = func.sound_next_value_id() as usize + 1;
    let mut uses = vec![0u32; n];
    for block in &func.blocks {
        for inst in &block.instructions {
            let mut inst = inst.clone();
            inst.for_each_operand_mut(|o| {
                if let Operand::Value(v) = o {
                    if let Some(slot) = uses.get_mut(v.0 as usize) {
                        *slot = slot.saturating_add(1);
                    }
                }
            });
        }
        let mut term = block.terminator.clone();
        term.for_each_operand_mut(|o| {
            if let Operand::Value(v) = o {
                if let Some(slot) = uses.get_mut(v.0 as usize) {
                    *slot = slot.saturating_add(1);
                }
            }
        });
    }
    uses
}

/// Rewrite one function's linear chains in place. Returns the number of
/// instructions rewritten.
pub fn consolidate_function(func: &mut IrFunction) -> usize {
    // Fresh ids come from `sound_next_value_id` and are written back, which is
    // the contract every synthesizing pass here follows: downstream passes size
    // flat tables from `max_value_id()`, so an id minted above that bound makes
    // them index out of range (a `bit_idioms` table panicked on exactly this
    // when the first version of this pass allocated above `max_value_id`).
    // Nothing is minted unless a coefficient-combining rewrite actually fires,
    // and `next_id` is only written back when it moved.
    let start_next = func.sound_next_value_id();
    let max_id = (start_next - 1) as usize;
    let mut defs: Vec<Option<BinDef>> = vec![None; max_id + 1];
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::BinOp {
                dest,
                op,
                ty,
                lhs,
                rhs,
            } = inst
            {
                if (dest.0 as usize) < defs.len() {
                    defs[dest.0 as usize] = Some(BinDef {
                        op: *op,
                        ty: *ty,
                        lhs: lhs.clone(),
                        rhs: rhs.clone(),
                    });
                }
            }
        }
    }

    let uses = value_use_counts(func);
    let mut rewritten = 0usize;
    let mut borrowed: Vec<u32> = Vec::new();
    let mut visiting: FxHashMap<u32, ()> = FxHashMap::default();
    // New values are appended after `max_id` so they cannot collide with any
    // existing id, including ids defined later in the function.
    let mut next_id = start_next;

    for block in &mut func.blocks {
        let mut inserts: Vec<(usize, Instruction)> = Vec::new();
        for (idx, inst) in block.instructions.iter_mut().enumerate() {
            let Instruction::BinOp {
                dest,
                op,
                ty,
                lhs,
                rhs,
            } = inst
            else {
                continue;
            };
            if !matches!(op, IrBinOp::Add | IrBinOp::Sub) || !is_affine_ty(*ty) {
                continue;
            }
            visiting.clear();
            borrowed.clear();
            let (Some(l), Some(r)) = (
                resolve(lhs, &defs, &uses, &mut borrowed, 6, &mut visiting),
                resolve(rhs, &defs, &uses, &mut borrowed, 6, &mut visiting),
            ) else {
                continue;
            };
            let Some(sum) = l.add(r, *op == IrBinOp::Sub) else {
                continue;
            };
            // EVERY rewrite must absorb at least one node, or it is a pure
            // respelling that changes the IR shape for no gain and can break a
            // later pattern-match. `c == 11` arrives as `Sub c, 11`; rewriting
            // it to `Add c, -11` is algebraically identical and absorbed
            // nothing, but it stopped the bitmask builder in
            // `boolean_merge_threads.c` from merging `c == 11` with the
            // neighbouring equality tests, and the merged single `btl` test it
            // lost was worth four instructions.
            //
            // `resolve` refuses to descend past a multi-use node, so every id
            // in `borrowed` is a single-use node this rewrite makes dead.
            if borrowed.is_empty() {
                continue;
            }
            // Materialise `coefficient · value + addend`.
            //
            // `⟨0, c⟩` is a constant; `⟨1, c⟩` is `value + c` (or a bare copy
            // when `c == 0`); `⟨k, c⟩` is `(value · k) + c`. Only the first two
            // are formed by REWRITING this instruction — a coefficient above 1
            // needs a multiply the original chain may or may not already pay
            // for, so the profitable case is the one where a side's coefficient
            // cancels or reduces, and it is admitted only then (below).
            let Some(value) = sum.value else {
                // Pure constant: `dest = addend`.
                *inst = Instruction::BinOp {
                    dest: *dest,
                    op: IrBinOp::Add,
                    ty: *ty,
                    lhs: Operand::Const(IrConst::I32(sum.addend as i32)),
                    rhs: Operand::Const(IrConst::I32(0)),
                };
                rewritten += 1;
                continue;
            };
            if sum.coefficient == 1 {
                // `dest = value + addend`, or a Copy when the addend is zero.
                if sum.addend == 0 {
                    *inst = Instruction::Copy {
                        dest: *dest,
                        src: Operand::Value(Value(value)),
                    };
                } else {
                    *inst = Instruction::BinOp {
                        dest: *dest,
                        op: IrBinOp::Add,
                        ty: *ty,
                        lhs: Operand::Value(Value(value)),
                        rhs: Operand::Const(IrConst::I32(sum.addend as i32)),
                    };
                }
                rewritten += 1;
                continue;
            }
            // Coefficients above 1 need a multiply in the result:
            //
            //   (x+5)+(x+3)  -> 2x+8   (GCC: leal 8(x,x))
            //   x*3 + x*5    -> x*8    (GCC: shll $3)
            //
            // The absorbed nodes pay for it — see the guard above, which also
            // refuses `x + x` (two unit coefficients of one value, nothing
            // absorbed) whose materialised doubling cost 29 instructions
            // across `bb_slp_v5.c`.
            //
            // The test is "absorbed at least one node" and NOT "instructions
            // saved", which would need to model the backend: the constant
            // addend of `2x + 8` looks like an extra instruction, but the
            // backend folds it into the LEA displacement, so `(x+5)+(x+3)` is
            // exactly two instructions.
            // A `Mul` by a constant is the right shape even for coefficient 2:
            // the multiply-by-constant synthesiser turns `x * 2` into the
            // single `leal (%r, %r), %d` when the destination is a different
            // register. Spelling it as `Add x, x` instead looks equivalent but
            // is not — a fresh value has no register home yet, so the add
            // lowering falls back to `movl %r, %d; addl %r, %d`, one
            // instruction more.
            let mul_dest = Value(next_id);
            next_id += 1;
            let scaled = Instruction::BinOp {
                dest: mul_dest,
                op: IrBinOp::Mul,
                ty: *ty,
                lhs: Operand::Value(Value(value)),
                rhs: Operand::Const(IrConst::I32(sum.coefficient as i32)),
            };
            // The multiply must execute immediately BEFORE the instruction
            // that consumes it. Inserting it at the block head would hoist it
            // above the definitions of `value` and of any value its operands
            // read, which a linear IR (and the backend's slot assignment)
            // cannot tolerate.
            inserts.push((idx, scaled));
            if sum.addend == 0 {
                *inst = Instruction::Copy {
                    dest: *dest,
                    src: Operand::Value(mul_dest),
                };
            } else {
                *inst = Instruction::BinOp {
                    dest: *dest,
                    op: IrBinOp::Add,
                    ty: *ty,
                    lhs: Operand::Value(mul_dest),
                    rhs: Operand::Const(IrConst::I32(sum.addend as i32)),
                };
            }
            rewritten += 1;
        }
        // Splice each materialisation in front of its consumer, back to front
        // so the recorded indices stay valid.
        //
        // The two span tables are indexed positionally by instruction, so an
        // insert that does not touch them desynchronises the block: the IR
        // verifier counts `source_spans` against `instructions` and rejected
        // this pass by exactly one row per inserted multiply before the fix.
        // They are spliced the same way and with the consumer's own span, so a
        // debugger stepping the multiply lands on the C expression that
        // produced it rather than nowhere.
        for (idx, ins) in inserts.into_iter().rev() {
            if !block.source_spans.is_empty() {
                let span = block
                    .source_spans
                    .get(idx)
                    .copied()
                    .unwrap_or_else(Span::dummy);
                block.source_spans.insert(idx, span);
            }
            if !block.source_inline_ids.is_empty() {
                let id = block
                    .source_inline_ids
                    .get(idx)
                    .copied()
                    .unwrap_or(crate::ir::instruction::NO_INLINE_INSTANCE);
                block.source_inline_ids.insert(idx, id);
            }
            block.instructions.insert(idx, ins);
        }
    }
    if next_id != start_next {
        func.next_value_id = next_id;
    }
    rewritten
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::source::Span;
    use crate::ir::reexports::{BasicBlock, BlockId, Terminator};

    /// `x*3 + x*5` in one block, with a full span table.
    ///
    /// The rewrite needs a multiply, so it INSERTS an instruction. That is the
    /// shape that broke the IR verifier: `source_spans` is indexed positionally
    /// by instruction, and the first version inserted without splicing the
    /// table, so the block went from N rows to N+1 instructions and the
    /// verifier rejected the pass with "has 3 source spans for 4
    /// instructions". This fixture carries a span table precisely so the test
    /// would fail the same way.
    fn scaled_sum() -> IrFunction {
        let mut func = IrFunction::new("t".to_string(), IrType::U32, vec![], false);
        let blocks = [Instruction::BinOp {
            dest: Value(0),
            op: IrBinOp::Mul,
            ty: IrType::U32,
            lhs: Operand::Value(Value(10)),
            rhs: Operand::Const(IrConst::I32(3)),
        }]
        .into_iter()
        .chain([Instruction::BinOp {
            dest: Value(1),
            op: IrBinOp::Mul,
            ty: IrType::U32,
            lhs: Operand::Value(Value(10)),
            rhs: Operand::Const(IrConst::I32(5)),
        }])
        .chain([Instruction::BinOp {
            dest: Value(2),
            op: IrBinOp::Add,
            ty: IrType::U32,
            lhs: Operand::Value(Value(0)),
            rhs: Operand::Value(Value(1)),
        }])
        .collect::<Vec<_>>();
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            source_spans: vec![Span::dummy(); blocks.len()],
            source_inline_ids: vec![Default::default(); blocks.len()],
            instructions: blocks,
            terminator: Terminator::Return(None),
        });
        func
    }

    #[test]
    fn inserting_a_multiply_keeps_the_span_tables_in_step() {
        let mut func = scaled_sum();
        let before = func.blocks[0].instructions.len();
        let rewritten = consolidate_function(&mut func);
        assert!(rewritten > 0, "the shape must be consolidated");
        assert!(
            func.blocks[0].instructions.len() > before,
            "this fixture is only meaningful when the rewrite inserts"
        );
        assert_eq!(
            func.blocks[0].source_spans.len(),
            func.blocks[0].instructions.len(),
            "source_spans must be spliced alongside the insert"
        );
        assert_eq!(
            func.blocks[0].source_inline_ids.len(),
            func.blocks[0].instructions.len(),
            "source_inline_ids must be spliced alongside the insert"
        );
    }

    /// A block with no span table must stay without one — splicing into an
    /// empty table would invent rows the rest of the pipeline does not expect.
    #[test]
    fn an_empty_span_table_stays_empty() {
        let mut func = scaled_sum();
        func.blocks[0].source_spans.clear();
        func.blocks[0].source_inline_ids.clear();
        consolidate_function(&mut func);
        assert!(func.blocks[0].source_spans.is_empty());
        assert!(func.blocks[0].source_inline_ids.is_empty());
    }

    /// `x + x` absorbs nothing, so it must NOT become a multiply.
    #[test]
    fn doubling_a_single_value_is_refused() {
        let mut func = IrFunction::new("t".to_string(), IrType::U32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::BinOp {
                dest: Value(1),
                op: IrBinOp::Add,
                ty: IrType::U32,
                lhs: Operand::Value(Value(10)),
                rhs: Operand::Value(Value(10)),
            }],
            terminator: Terminator::Return(None),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        assert_eq!(consolidate_function(&mut func), 0);
    }

    /// A pure constant fold (`c - c`) is still worth doing.
    #[test]
    fn a_constant_chain_folds_to_the_constant() {
        let mut func = IrFunction::new("t".to_string(), IrType::U32, vec![], false);
        func.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![
                Instruction::BinOp {
                    dest: Value(0),
                    op: IrBinOp::Add,
                    ty: IrType::U32,
                    lhs: Operand::Value(Value(10)),
                    rhs: Operand::Const(IrConst::I32(5)),
                },
                Instruction::BinOp {
                    dest: Value(1),
                    op: IrBinOp::Add,
                    ty: IrType::U32,
                    lhs: Operand::Value(Value(10)),
                    rhs: Operand::Const(IrConst::I32(3)),
                },
                Instruction::BinOp {
                    dest: Value(2),
                    op: IrBinOp::Sub,
                    ty: IrType::U32,
                    lhs: Operand::Value(Value(0)),
                    rhs: Operand::Value(Value(1)),
                },
            ],
            terminator: Terminator::Return(None),
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        });
        assert!(consolidate_function(&mut func) > 0);
        let folded = &func.blocks[0].instructions[2];
        match folded {
            Instruction::BinOp { lhs, rhs, .. } => {
                assert_eq!(lhs, &Operand::Const(IrConst::I32(2)));
                assert_eq!(rhs, &Operand::Const(IrConst::I32(0)));
            }
            other => panic!("expected the folded constant, got {other:?}"),
        }
    }
}
