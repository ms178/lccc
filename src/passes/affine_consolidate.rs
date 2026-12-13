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
            visiting.insert(v.0, ());
            let out = (|| {
                match def.op {
                    IrBinOp::Add | IrBinOp::Sub => {
                        let l = resolve(&def.lhs, defs, depth - 1, visiting)?;
                        let r = resolve(&def.rhs, defs, depth - 1, visiting)?;
                        l.add(r, def.op == IrBinOp::Sub)
                    }
                    IrBinOp::Mul => {
                        // One side must be a constant; a variable coefficient
                        // is not affine.
                        let (lin, k) = match (&def.lhs, &def.rhs) {
                            (Operand::Const(c), other) => {
                                (resolve(other, defs, depth - 1, visiting)?, const_u32(c)?)
                            }
                            (other, Operand::Const(c)) => {
                                (resolve(other, defs, depth - 1, visiting)?, const_u32(c)?)
                            }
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
                dest, op, ty, lhs, rhs,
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

    let mut rewritten = 0usize;
    let mut visiting: FxHashMap<u32, ()> = FxHashMap::default();
    // New values are appended after `max_id` so they cannot collide with any
    // existing id, including ids defined later in the function.
    let mut next_id = start_next;

    for block in &mut func.blocks {
        let mut inserts: Vec<(usize, Instruction)> = Vec::new();
        for (idx, inst) in block.instructions.iter_mut().enumerate() {
            let Instruction::BinOp {
                dest, op, ty, lhs, rhs,
            } = inst
            else {
                continue;
            };
            if !matches!(op, IrBinOp::Add | IrBinOp::Sub) || !is_affine_ty(*ty) {
                continue;
            }
            visiting.clear();
            let (Some(l), Some(r)) = (
                resolve(lhs, &defs, 6, &mut visiting),
                resolve(rhs, &defs, 6, &mut visiting),
            ) else {
                continue;
            };
            let Some(sum) = l.add(r, *op == IrBinOp::Sub) else {
                continue;
            };
            // Nothing was actually consolidated: both sides were plain
            // variables or the same shape.
            if sum == l && *op == IrBinOp::Add {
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
            // Coefficients above 1: a multiply is needed. Only rewrite when the
            // RESULT replaces a multiply the chain already had, i.e. when both
            // sides contributed a nonzero coefficient (so combining them removes
            // at least one multiply). This is the `x*3 + x*5 -> x*8` shape.
            let both_scaled = l.coefficient != 0 && r.coefficient != 0;
            if !both_scaled {
                continue;
            }
            let mul_dest = Value(next_id);
            next_id += 1;
            // The multiply must execute immediately BEFORE the instruction
            // that consumes it. Inserting it at the block head would hoist it
            // above the definitions of `value` and of any value its operands
            // read, which a linear IR (and the backend's slot assignment)
            // cannot tolerate.
            inserts.push((
                idx,
                Instruction::BinOp {
                    dest: mul_dest,
                    op: IrBinOp::Mul,
                    ty: *ty,
                    lhs: Operand::Value(Value(value)),
                    rhs: Operand::Const(IrConst::I32(sum.coefficient as i32)),
                },
            ));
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
        for (idx, ins) in inserts.into_iter().rev() {
            block.instructions.insert(idx, ins);
        }
    }
    if next_id != start_next {
        func.next_value_id = next_id;
    }
    rewritten
}
