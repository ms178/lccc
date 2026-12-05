//! Constant expression evaluation for semantic analysis.
//!
//! This module provides compile-time constant evaluation using only sema-available
//! state (TypeContext, SymbolTable, ExprTypeChecker). It returns `IrConst` values
//! matching the lowerer's richer result type, enabling:
//! - Float literal evaluation (F32, F64, LongDouble)
//! - Proper cast chain evaluation with bit-width tracking
//! - Binary operations with type-aware signedness semantics
//! - sizeof/alignof via sema's type resolution
//!
//! Shared pure-evaluation logic (literal eval, builtin folding, sub-int promotion,
//! binary operation arithmetic) lives in `common::const_eval` and `common::const_arith`,
//! called by both this module and `ir::lowering::const_eval`.
//!
//! The lowerer's const_eval.rs handles additional lowering-specific cases:
//! - Global address expressions (&x, func, arr)
//! - func_state const local values
//! - Pointer arithmetic on global addresses
//!   These remain in the lowerer since they require IR-level state.

use super::analysis::{FunctionInfo, ParamOverlay};
use super::type_context::TypeContext;
use crate::common::const_arith;
use crate::common::const_eval as shared_const_eval;
use crate::common::fx_hash::FxHashMap;
use crate::common::symbol_table::{FoldedValue, SymbolTable};
use crate::common::types::{CType, ExtVectorLayout, PtrQuals};
use crate::frontend::parser::ast::{
    BinOp, DerivedDeclarator, Expr, ExprId, SizeofArg, StructFieldDecl, TypeSpecifier, UnaryOp,
};
use crate::ir::reexports::IrConst;
use std::cell::RefCell;

#[path = "const_eval_complex.rs"]
mod complex;

/// Map from AST expression node identity to its pre-computed compile-time constant.
///
/// Keyed by [`ExprId`], the same type-safe identity key used by `ExprTypeMap`.
/// During sema's AST walk, expressions that can be evaluated at compile time
/// have their `IrConst` values stored here. The lowerer consults this map as
/// an O(1) fast path before falling back to its own `eval_const_expr`.
pub type ConstMap = FxHashMap<ExprId, IrConst>;

/// A source warning must retain operators that a value-only proof can erase.
/// Constant-query operands are value proofs even inside a source diagnostic;
/// ordinary const objects participate there only in optimized function scope.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConstantProofMode {
    Value {
        fold_query_objects: bool,
    },
    Diagnostic {
        fold_query_objects: bool,
        preserve_operators: bool,
    },
}

/// Constant expression evaluator using only sema-available state.
///
/// This evaluator is created fresh for each expression evaluation, borrowing
/// the sema state it needs. It is stateless and does not modify anything.
///
/// When `const_values` and `expr_types` caches are provided, previously-computed
/// results are returned in O(1) instead of re-traversing the AST. This prevents
/// exponential blowup on deeply nested expressions.
pub struct SemaConstEval<'a> {
    /// Type context for typedef, enum, and struct layout resolution.
    pub types: &'a TypeContext,
    /// Symbol table for variable type lookup.
    pub symbols: &'a SymbolTable,
    /// Function signatures for return type resolution in sizeof(expr).
    pub functions: &'a FxHashMap<String, FunctionInfo>,
    /// Pre-computed constant values from bottom-up sema walk (memoization cache).
    pub const_values: Option<&'a FxHashMap<ExprId, IrConst>>,
    /// Pre-computed expression types from bottom-up sema walk.
    pub expr_types: Option<&'a FxHashMap<ExprId, CType>>,
    /// Binary operators the bottom-up walk found not constant.
    pub not_const: Option<&'a crate::common::fx_hash::FxHashSet<ExprId>>,
    /// The TU's builtin policy (the CLI's `-fno-builtin` family): bare
    /// library spellings must not fold when the policy withdraws them, in
    /// constant expressions exactly as in static initializers.
    pub builtin_policy: crate::common::pass_policy::BuiltinFlags,
    /// Set while the initializer of an object with static storage is
    /// evaluated (GCC's `folding_initializer`; the lowerer's flag of the same
    /// name): `__builtin_constant_p` must then answer now, 0 unless proven,
    /// because nothing later can prove it (GCC 16.2 accepts `static int b =
    /// __builtin_constant_p(n++);` with `b == 0`, `n` untouched).  Elsewhere
    /// an unproven answer stays deferred for inlining and propagation.
    pub folding_initializer: bool,
    /// The TU is C90/C94 (`-std=c89`/`gnu89`), whose integer constant
    /// expressions admit an overflowing signed left shift; passed on to the
    /// type checker's ICE test (see `ice.rs`).
    pub pre_c99: bool,
    /// Only C23 named constants (6.6p7) name values: enumerators and
    /// `constexpr` objects. A plain `const` object's folded value -- GCC's
    /// static-initializer extension -- is no constant here (`const int k = 1;
    /// _Static_assert(k, "");` is "not constant": GCC 16.2). Set for static
    /// assertions; the bottom-up cache, which holds such values, is skipped.
    pub named_constants_only: bool,
    /// Value-only identities may discard unknown, unobservable inputs (x * 0,
    /// equal conditional arms). Source diagnostics must still see those
    /// operators, even when an immediate/value context can prove their result.
    pub proof_mode: ConstantProofMode,
    /// Captured lexical identities for nested calls, when the sema walk has them.
    pub call_entities: Option<&'a FxHashMap<ExprId, String>>,
    /// Temporary parameter/enumerator scope active while resolving a parameter list.
    pub(crate) param_overlay: Option<&'a RefCell<Vec<ParamOverlay>>>,
}

impl<'a> SemaConstEval<'a> {
    /// Try to evaluate a constant expression at compile time.
    ///
    /// Returns `Some(IrConst)` for expressions that can be fully evaluated using
    /// sema state. Returns `None` for expressions that require lowering state
    /// (global addresses, runtime values, etc.).
    /// Evaluate an expression the language requires to be constant now --
    /// the condition of `__builtin_choose_expr` -- in GCC's
    /// `folding_initializer` mode: `__builtin_constant_p` answers 0 unless
    /// proven, because the choice is made before any pass could prove more
    /// (GCC 16.2 and Clang 23.1.3 select `x` in
    /// `__builtin_choose_expr(__builtin_constant_p(x), 100, x)` for a
    /// parameter `x`, even when every caller passes a constant).
    pub fn eval_required_constant(&self, expr: &Expr) -> Option<IrConst> {
        SemaConstEval {
            builtin_policy: self.builtin_policy.clone(),
            folding_initializer: true,
            ..*self
        }
        .eval_const_expr(expr)
    }

    pub fn eval_const_expr(&self, expr: &Expr) -> Option<IrConst> {
        // Memoization: if this expression's constant value was already computed
        // during the bottom-up sema walk, return it in O(1).
        let has_param_overlay = self.param_overlay.is_some_and(|o| !o.borrow().is_empty());
        if !has_param_overlay && let Some(cache) = self.const_values {
            if let Some(cached) = cache.get(&expr.id()) {
                return Some(*cached);
            }
        }
        if !has_param_overlay
            && matches!(expr, Expr::BinaryOp(..))
            && self.not_const.is_some_and(|s| s.contains(&expr.id()))
        {
            return None;
        }

        match expr {
            // Literals: delegate to shared evaluation
            Expr::IntLiteral(..)
            | Expr::LongLiteral(..)
            | Expr::LongLongLiteral(..)
            | Expr::UIntLiteral(..)
            | Expr::ULongLiteral(..)
            | Expr::ULongLongLiteral(..)
            | Expr::CharLiteral(..)
            | Expr::FloatLiteral(..)
            | Expr::FloatLiteralF32(..)
            | Expr::FloatLiteralLongDouble(..)
            | Expr::FloatLiteralF128(..)
            | Expr::FloatLiteralHalf(..) => shared_const_eval::eval_literal(expr),

            Expr::UnaryOp(UnaryOp::Plus, inner, _) => self.eval_const_expr(inner),
            // Of a real operand, `__real__` is the value and `__imag__` a zero
            // of its type (GCC 16.2 folds both; complex constants are not
            // modelled here).
            Expr::UnaryOp(op @ (UnaryOp::RealPart | UnaryOp::ImagPart), inner, _) => {
                let val = self.eval_const_expr(inner)?;
                if *op == UnaryOp::RealPart {
                    return Some(val);
                }
                Some(match val {
                    IrConst::F32(_) => IrConst::F32(0.0),
                    IrConst::F64(_) => IrConst::F64(0.0),
                    IrConst::I8(_) => IrConst::I8(0),
                    IrConst::I16(_) => IrConst::I16(0),
                    IrConst::I32(_) => IrConst::I32(0),
                    IrConst::I64(_) => IrConst::I64(0),
                    IrConst::I128(_) => IrConst::I128(0),
                    IrConst::Zero => IrConst::Zero,
                    IrConst::LongDouble(..) | IrConst::D32(_) | IrConst::D64(_) => return None,
                })
            }
            Expr::UnaryOp(UnaryOp::Neg, inner, _) => {
                let val = self.eval_const_expr(inner)?;
                let inner_ct = self.const_ctype(inner);
                if matches!(inner_ct, Some(CType::Float16 | CType::BFloat16)) {
                    let bits = shared_const_eval::half_bits_of(&val)?;
                    return Some(IrConst::I16((bits ^ 0x8000) as i16));
                }
                if matches!(inner_ct, Some(CType::Float128)) {
                    // Negation flips the binary128 sign bit (-0.0Q, -NaN).
                    let IrConst::I128(bits) = val else {
                        return None;
                    };
                    return Some(IrConst::I128(bits ^ i128::MIN));
                }
                let is_unsigned = self.is_expr_unsigned(inner);
                // C11 6.5.3.3p1 + 6.3.1.3p2: `-x` has the operand's promoted
                // type, and an unsigned result reduces modulo 2^width of that
                // type. The rule (including the 64-bit-carrier reduction)
                // lives in the shared folder so the sema and lowering
                // evaluators cannot drift: they used to ask the same
                // question two different ways.
                shared_const_eval::negate_const_promoted(
                    val,
                    is_unsigned,
                    self.operand_size_for_unary(inner),
                )
            }
            Expr::UnaryOp(UnaryOp::BitNot, inner, _) => {
                let val = self.eval_const_expr(inner)?;
                let is_unsigned = self.is_expr_unsigned(inner);
                // C11 6.5.3.3p4: `~x` likewise has the operand's promoted
                // type, so `~0u` is 0xFFFFFFFF (I64 carrier) and not
                // 0xFFFFFFFF_00000000, which used to flip a short-circuit
                // use (regress_logical_and_const_bitnot_short_circuit).
                // Single definition, shared with the lowering folder.
                shared_const_eval::bitnot_const_promoted(
                    val,
                    is_unsigned,
                    self.operand_size_for_unary(inner),
                )
            }

            // Logical NOT
            Expr::UnaryOp(UnaryOp::LogicalNot, inner, _) => {
                if let Some(val) = self.eval_const_expr(inner) {
                    Some(IrConst::I64(if self.const_truth(&val, inner) {
                        0
                    } else {
                        1
                    }))
                } else if Self::expr_is_always_nonzero(inner) {
                    Some(IrConst::I64(0))
                } else {
                    None
                }
            }

            // Binary operations
            Expr::BinaryOp(op, lhs, rhs, _) => {
                let l = self.eval_const_expr(lhs);
                let r = self.eval_const_expr(rhs);
                if let (Some(lv), Some(rv)) = (&l, &r) {
                    // Derive operand CTypes for signedness/width determination.
                    let lhs_ctype = self
                        .lookup_expr_type(lhs)
                        .or_else(|| self.infer_expr_ctype(lhs))
                        .or_else(|| Self::ctype_from_ir_const(lv));
                    let rhs_ctype = self
                        .lookup_expr_type(rhs)
                        .or_else(|| self.infer_expr_ctype(rhs))
                        .or_else(|| Self::ctype_from_ir_const(rv));
                    // Pass the UNPROMOTED size/signedness: the shared helper
                    // performs C11 6.3.1.1 integer promotion (sub-int types,
                    // including unsigned ones, become signed int). Clamping
                    // the size to 4 here while forwarding `ct.is_unsigned()`
                    // mis-typed `(uint8_t)201 | (int16_t)-1` as unsigned int.
                    let lhs_size = lhs_ctype.as_ref().map_or(4, |ct| self.ctype_size(ct));
                    let lhs_unsigned = lhs_ctype.as_ref().is_some_and(|ct| ct.is_unsigned());
                    let rhs_size = rhs_ctype.as_ref().map_or(4, |ct| self.ctype_size(ct));
                    let rhs_unsigned = rhs_ctype.as_ref().is_some_and(|ct| ct.is_unsigned());
                    // F33: _Float128 constants ride the I128 carrier, so the
                    // shared folders would compute on their BITS. A binop
                    // with a _Float128 side folds exactly in binary128 (the
                    // common type, C23 6.3.1.8); anything it cannot fold
                    // (pointer operands, constraint violations) declines.
                    // Sema never produces D32/D64 constants.
                    let wide_side = |ct: &Option<CType>| matches!(ct, Some(CType::Float128));
                    if wide_side(&lhs_ctype) || wide_side(&rhs_ctype) {
                        let l128 = shared_const_eval::f128_bytes_of(lv, lhs_ctype.as_ref())?;
                        let r128 = shared_const_eval::f128_bytes_of(rv, rhs_ctype.as_ref())?;
                        return shared_const_eval::fold_f128_binop(op, &l128, &r128);
                    }
                    let half_side =
                        |ct: &Option<CType>| ct.as_ref().is_some_and(CType::is_half_float);
                    if half_side(&lhs_ctype) || half_side(&rhs_ctype) {
                        if let Some(res) = shared_const_eval::fold_half_binop(
                            op,
                            lv,
                            lhs_ctype.as_ref(),
                            rv,
                            rhs_ctype.as_ref(),
                        ) {
                            return Some(res);
                        }
                        // Mixed with float/double/long double: widen the half side(s) to exact f64/f32!
                        let widen = |v: &IrConst, ct: &Option<CType>| -> Option<IrConst> {
                            match ct {
                                Some(CType::Float16) => {
                                    Some(IrConst::F32(crate::common::half_float::f16_bits_to_f32(
                                        shared_const_eval::half_bits_of(v)?,
                                    )))
                                }
                                Some(CType::BFloat16) => {
                                    Some(IrConst::F32(crate::common::half_float::bf16_bits_to_f32(
                                        shared_const_eval::half_bits_of(v)?,
                                    )))
                                }
                                _ => Some(*v),
                            }
                        };
                        let lv_w = widen(lv, &lhs_ctype)?;
                        let rv_w = widen(rv, &rhs_ctype)?;
                        return shared_const_eval::eval_binop_with_types(
                            op,
                            &lv_w,
                            &rv_w,
                            lhs_size.max(4),
                            lhs_unsigned,
                            rhs_size.max(4),
                            rhs_unsigned,
                        );
                    }
                    let result = shared_const_eval::eval_binop_with_types(
                        op,
                        lv,
                        rv,
                        lhs_size,
                        lhs_unsigned,
                        rhs_size,
                        rhs_unsigned,
                    );
                    if result.is_some() {
                        return result;
                    }
                }
                // A deferred query (or an unobservable integer read) times
                // zero is zero independently of its later value. Keep all 128
                // bits when recognizing zero, and never apply this to FP.
                if *op == BinOp::Mul
                    && ((l.is_some_and(|v| v.to_i128() == Some(0))
                        && self.discardable_constant_input(rhs))
                        || (r.is_some_and(|v| v.to_i128() == Some(0))
                            && self.discardable_constant_input(lhs)))
                {
                    let left = self.infer_expr_ctype(lhs)?;
                    let right = self.infer_expr_ctype(rhs)?;
                    if left.is_integer() && right.is_integer() {
                        return Some(
                            if CType::usual_arithmetic_conversion(&left, &right).size() > 8 {
                                IrConst::I128(0)
                            } else {
                                IrConst::I64(0)
                            },
                        );
                    }
                }
                // For LogicalOr/LogicalAnd, handle string literals and other
                // always-nonzero expressions that can't be folded to numeric values.
                if *op == BinOp::LogicalOr {
                    // Sound short-circuit folding: `||` skips the RHS only when
                    // the LHS is truthy. Folding to 1 via a truthy RHS while the
                    // LHS is UNKNOWN drops the LHS's side effects (e.g.
                    // `(*q = 10) || 60`); only the LHS-side short-circuit (or a
                    // known-pure LHS constant) permits folding.
                    let l_nonzero = l.as_ref().is_some_and(|v| self.const_truth(v, lhs))
                        || Self::expr_is_always_nonzero(lhs);
                    let r_nonzero = r.as_ref().is_some_and(|v| self.const_truth(v, rhs))
                        || Self::expr_is_always_nonzero(rhs);
                    if l_nonzero || (r_nonzero && l.is_some()) {
                        return Some(IrConst::I64(1));
                    }
                    if l.as_ref().is_some_and(|v| !self.const_truth(v, lhs))
                        && r.as_ref().is_some_and(|v| !self.const_truth(v, rhs))
                    {
                        return Some(IrConst::I64(0));
                    }
                }
                if *op == BinOp::LogicalAnd {
                    // Sound short-circuit folding: `&&` skips the RHS only when
                    // the LHS is falsy. Folding to 0 via a falsy RHS while the
                    // LHS is UNKNOWN drops the LHS's side effects; only the
                    // LHS-side short-circuit (or a known-pure LHS constant) is
                    // safe to fold.
                    if l.as_ref().is_some_and(|v| !self.const_truth(v, lhs))
                        || (r.as_ref().is_some_and(|v| !self.const_truth(v, rhs)) && l.is_some())
                    {
                        return Some(IrConst::I64(0));
                    }
                    let l_nonzero = l.as_ref().is_some_and(|v| self.const_truth(v, lhs))
                        || Self::expr_is_always_nonzero(lhs);
                    let r_nonzero = r.as_ref().is_some_and(|v| self.const_truth(v, rhs))
                        || Self::expr_is_always_nonzero(rhs);
                    if l_nonzero && r_nonzero {
                        return Some(IrConst::I64(1));
                    }
                }
                None
            }

            // Cast expressions with proper bit-width tracking
            Expr::Cast(target_type, inner, _, _) => {
                let target_ctype = self.type_spec_to_ctype(target_type);
                let src_val = self.eval_const_expr(inner)?;

                // _Float128 on either side converts by value (its I128
                // carrier is not an integer: `(int)2.75Q` is 2, and
                // `(_Float128)3` is binary128 3.0, not the bit pattern 3).
                let src_ctype = self.const_ctype(inner);
                if target_ctype.is_half_float()
                    || src_ctype.as_ref().is_some_and(CType::is_half_float)
                {
                    return shared_const_eval::cast_half_const(
                        &src_val,
                        src_ctype.as_ref(),
                        &target_ctype,
                    );
                }
                if target_ctype == CType::Float128 {
                    let bytes = shared_const_eval::f128_bytes_of(&src_val, src_ctype.as_ref())?;
                    return Some(IrConst::I128(u128::from_le_bytes(bytes) as i128));
                }
                if matches!(src_ctype, Some(CType::Float128)) {
                    let IrConst::I128(bits) = src_val else {
                        return None;
                    };
                    return shared_const_eval::f128_to_ctype(
                        &(bits as u128).to_le_bytes(),
                        &target_ctype,
                    );
                }

                // Handle float source types: use value-based conversion.
                // A long double converts from its value in the target format
                // (x87: 64-bit significand), never from its f64 shadow.
                if let IrConst::LongDouble(_, bytes) = &src_val {
                    let value = crate::common::long_double::long_double_value_bytes(bytes);
                    return shared_const_eval::f128_to_ctype(&value, &target_ctype);
                }
                // float/double are exact in binary128, so one converter
                // serves every binary floating source (target-width `long`,
                // target-signedness `char`, single rounding to `float`).
                if let IrConst::F32(_) | IrConst::F64(_) = src_val {
                    let fv = src_val.to_f64()?;
                    let value = crate::common::long_double::f64_to_f128_bytes_lossless(fv);
                    return shared_const_eval::f128_to_ctype(&value, &target_ctype);
                }

                // An integer source. The constant is the operand's value,
                // sign- or zero-extended by the type the operand has, so
                // its own bits are the integer to convert. Sema makes no
                // decimal constant; one that ever arrived here has no
                // integer value and stays unfolded.
                //
                // The operand used to be walked a second time, re-deriving
                // the bits by truncating at each cast on the way as if every
                // one were an integer of the cast's size: a floating cast in
                // a chain was a truncation to 32 or 64 bits and a long
                // double leaf was 0 (`(long)(int)(long double)5.9L` folded
                // to 0, `(long long)(float)3000000000u` to -1294967296).
                let value = match src_val {
                    IrConst::I128(v) => v,
                    ref other => i128::from(other.to_i64()?),
                };
                // Whether a set top bit is a value bit. The carrier answers
                // for a type narrower than itself; an `unsigned long` or an
                // `unsigned __int128` with that bit set needs its type, and
                // only where the conversion reads the bit as more than a
                // bit: into a wider integer or a floating type.
                let reads_magnitude = matches!(
                    target_ctype,
                    CType::Float
                        | CType::Double
                        | CType::LongDouble
                        | CType::Int128
                        | CType::UInt128
                );
                let unsigned_source = if value < 0 && reads_magnitude {
                    self.lookup_expr_type(inner)
                        .or_else(|| self.infer_expr_ctype(inner))
                        .filter(CType::is_unsigned)
                } else {
                    None
                };
                let (value, unsigned) = match unsigned_source {
                    // The bits of the operand's type are its value.
                    Some(ct) => match self.ctype_size(&ct) * 8 {
                        bits @ 1..=127 => (value & ((1i128 << bits) - 1), false),
                        _ => (value, true),
                    },
                    None => (value, false),
                };
                self.integer_const_to_ctype(value, unsigned, &target_ctype)
            }

            // A member of a C23 `constexpr` structure or union object (or a
            // `(constexpr T){...}` compound literal), reached by `.`, is a named constant.
            Expr::MemberAccess(..) => {
                let mut path = String::new();
                let mut cur = expr;
                while let Expr::MemberAccess(base, field, _) = cur {
                    path.insert_str(0, field);
                    path.insert(0, '.');
                    cur = base;
                }
                match cur {
                    Expr::Identifier(name, _) => {
                        Some(self.symbols.constexpr_member(name, &path)?.to_ir_const())
                    }
                    Expr::CompoundLiteral(ts, init, _, st) if st.is_constexpr => {
                        if let Some(val) = self
                            .types
                            .constexpr_compound_literals
                            .get(&(crate::frontend::parser::ast::ExprId::of(cur), path.clone()))
                        {
                            return Some(val.to_ir_const());
                        }
                        self.eval_constexpr_cl_path(ts, init, &path)
                    }
                    _ => None,
                }
            }

            Expr::CompoundLiteral(ts, init, _, st) if st.is_constexpr => {
                if let Some(val) = self.types.constexpr_compound_literals.get(&(
                    crate::frontend::parser::ast::ExprId::of(expr),
                    String::new(),
                )) {
                    return Some(val.to_ir_const());
                }
                self.eval_constexpr_cl_path(ts, init, "")
            }

            Expr::BitCast(target_spec, src_expr, _) => {
                self.eval_bit_cast_const(target_spec, src_expr)
            }

            // Identifier: enum constants
            Expr::Identifier(name, _) => {
                if let Some(overlay) = self.param_overlay {
                    let entries = overlay.borrow();
                    for entry in entries.iter().rev() {
                        match entry {
                            ParamOverlay::Symbol(n, _) if n == name => return None,
                            ParamOverlay::Enum(n, val, _) if n == name => {
                                return Some(IrConst::I64(*val));
                            }
                            _ => {}
                        }
                    }
                }
                // Objects and enumerators share the ordinary-identifier
                // namespace (C11 6.2.3), so the innermost visible declaration
                // decides. A folded const object's value comes first; any other
                // object, function or typedef hides an enumerator of the same
                // name (`enum { A = 1 }; void f(void) { int A = 5;
                // _Static_assert(A, ""); }` is not constant: GCC 16.2).
                if let Some(val) = self
                    .symbols
                    .folded_value(name)
                    .filter(|_| !self.named_constants_only || self.symbols.is_constexpr(name))
                {
                    return Some(val.to_ir_const());
                }
                if self
                    .symbols
                    .lookup_ordinary(name)
                    .is_some_and(|(_, enumerator)| !enumerator)
                {
                    return None;
                }
                self.types
                    .enum_constants
                    .get(name)
                    .map(|constant| IrConst::I64(constant.value))
            }

            // sizeof
            Expr::Sizeof(arg, _) => {
                let size = match arg.as_ref() {
                    SizeofArg::Type(ts) => self.sizeof_type_spec(ts),
                    SizeofArg::Expr(e) => self.sizeof_expr(e),
                };
                size.map(|s| IrConst::I64(s as i64))
            }

            // _Countof (C2y 6.5.3.5 / GCC 16)
            Expr::Countof(arg, _) => {
                let count = match arg.as_ref() {
                    SizeofArg::Type(ts) => self.countof_type_spec(ts),
                    SizeofArg::Expr(e) => self.countof_expr(e),
                };
                count.map(|c| IrConst::I64(c as i64))
            }

            // _Alignof - C11 standard: GCC's min_align_of_type (TYPE_ALIGN
            // capped at BIGGEST_ALIGNMENT for non-user-aligned types).
            Expr::Alignof(ts, _) => {
                let align = self.c11_alignof_type_spec(ts);
                Some(IrConst::I64(align as i64))
            }

            // __alignof(type) / __alignof__(type) - GCC extension, returns preferred alignment.
            // On i686: __alignof__(long long) == 8, _Alignof(long long) == 4.
            Expr::GnuAlignof(ts, _) => {
                let align = self.preferred_alignof_type_spec(ts);
                Some(IrConst::I64(align as i64))
            }

            // __alignof__(expr) / _Alignof(expr) - alignment of expression's type.
            Expr::AlignofExpr(inner_expr, _) => self.eval_alignof_expr_const(inner_expr, false),
            Expr::GnuAlignofExpr(inner_expr, _) => self.eval_alignof_expr_const(inner_expr, true),

            // A generic selection is a constant expression when the selected
            // association is (C11 6.5.1.1p4); the controlling expression is
            // not evaluated. Same selection rule as the type checker.
            Expr::GenericSelection(controlling, associations, _) => {
                let index = self
                    .type_checker()
                    .generic_selection_index(controlling, associations)?;
                self.eval_const_expr(&associations[index].expr)
            }

            // Ternary conditional
            Expr::Conditional(cond, then_e, else_e, _) => {
                if shared_const_eval::string_literal_condition(cond) {
                    return self.eval_const_expr(then_e);
                }
                if let Some(cond_val) = self.eval_const_expr(cond) {
                    let live = if self.const_truth(&cond_val, cond) {
                        then_e
                    } else {
                        else_e
                    };
                    return self.eval_conditional_arm(live, then_e, else_e);
                }
                // A deferred query need not be answered when both arms have
                // the same value AFTER the common-type conversion. Do not
                // erase a volatile/atomic read or a side-effecting condition.
                if !self.discardable_constant_input(cond) {
                    return None;
                }
                let a = self.eval_conditional_arm(then_e, then_e, else_e)?;
                let b = self.eval_conditional_arm(else_e, then_e, else_e)?;
                // Numeric equality would merge +0.0 with -0.0 (and erase the
                // selected sign). Constant identity is bitwise, not arithmetic.
                (a.to_hash_key() == b.to_hash_key()).then_some(a)
            }

            // GNU conditional (a ?: b)
            Expr::GnuConditional(cond, else_e, _) => {
                // `a ?: b` obeys the same common-type rule as `a ? a : b`:
                // `-1 ?: 1u` is an `unsigned int` holding 4294967295.
                let cond_val = self.eval_const_expr(cond)?;
                let live = if self.const_truth(&cond_val, cond) {
                    cond
                } else {
                    else_e
                };
                self.eval_conditional_arm(live, cond, else_e)
            }

            // __builtin_types_compatible_p
            Expr::BuiltinTypesCompatibleP(type1, type2, qualifiers1, qualifiers2, _) => {
                let ctype1 = self.type_spec_to_ctype(type1);
                let ctype2 = self.type_spec_to_ctype(type2);
                fn qualifier_levels(ty: &CType) -> usize {
                    match ty {
                        CType::Pointer(inner, _) | CType::Array(inner, _) => {
                            1 + qualifier_levels(inner)
                        }
                        _ => 1,
                    }
                }
                // `CCC_DEBUG_TYPES_COMPATIBLE=1` explains every answer: the two
                // type names as parsed, the two CType conversions, the qualifier
                // levels and the two independent halves of the verdict.  A wrong
                // answer here is a silently wrong constant in code that is
                // *specified* by it, so the reasoning must be inspectable.
                if std::env::var_os("CCC_DEBUG_TYPES_COMPATIBLE").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[types-compatible] {t1:?} vs {t2:?}: quals {q1:?}/{q2:?} \
                         levels {l1}/{l2} types_equal={teq} quals_compatible={qok}",
                        t1 = ctype1,
                        t2 = ctype2,
                        q1 = qualifiers1,
                        q2 = qualifiers2,
                        l1 = qualifier_levels(&ctype1),
                        l2 = qualifier_levels(&ctype2),
                        teq = self.ctypes_compatible(&ctype1, &ctype2),
                        qok = crate::frontend::parser::ast::nested_type_qualifiers_compatible(
                            qualifiers1,
                            qualifier_levels(&ctype1),
                            qualifiers2,
                            qualifier_levels(&ctype2),
                        ),
                    ));
                }
                let compatible = crate::frontend::parser::ast::nested_type_qualifiers_compatible(
                    qualifiers1,
                    qualifier_levels(&ctype1),
                    qualifiers2,
                    qualifier_levels(&ctype2),
                ) && self.ctypes_compatible(&ctype1, &ctype2);
                Some(IrConst::I64(compatible as i64))
            }

            // AddressOf for offsetof patterns: &((type*)0)->member
            Expr::AddressOf(inner, _) => self.eval_offsetof_pattern(inner),

            // Handle compile-time builtin function calls in constant expressions.
            Expr::FunctionCall(func, args, _) => self.eval_call_const(func, args),

            _ => None,
        }
    }

    /// A small, deliberately closed set of unknown values that can be dropped
    /// by equal-arm / integer-zero identities. A constant query never evaluates
    /// its argument. Ordinary object reads require known non-volatile and
    /// non-atomic qualifiers; calls, dereferences and compound expressions stay
    /// conservative rather than inventing a second general effect analysis.
    fn discardable_constant_input(&self, expr: &Expr) -> bool {
        if matches!(
            self.proof_mode,
            ConstantProofMode::Diagnostic {
                preserve_operators: true,
                ..
            }
        ) {
            return false;
        }
        match expr {
            Expr::FunctionCall(callee, args, _) => {
                args.len() == 1
                    && matches!(&**callee, Expr::Identifier(name, _) if name == "__builtin_constant_p")
                    && self.constant_query_is_builtin()
            }
            Expr::Identifier(..) => {
                self.infer_expr_ctype(expr)
                    .is_some_and(|ty| ty.is_integer())
                    && self
                        .type_checker()
                        .lvalue_object_cvr(expr)
                        .is_some_and(|cvr| cvr & (PtrQuals::VOLATILE | PtrQuals::ATOMIC) == 0)
            }
            _ => false,
        }
    }

    fn eval_conditional_arm(&self, live: &Expr, then_e: &Expr, else_e: &Expr) -> Option<IrConst> {
        let value = self.eval_const_expr(live)?;
        // The result is a value of the operator's C common type (C11
        // 6.5.15p5), so the live arm's constant must be reinterpreted at
        // that width: folding `1 ? -1 : 1u` to a bare -1 loses the
        // `unsigned int` value 4294967295, and every enclosing conversion
        // then sign-extends it instead of zero-extending it. Likewise,
        // an integer branch of a floating conditional converts by its
        // own signedness and a float branch widens to double/long double.
        match (self.infer_expr_ctype(then_e), self.infer_expr_ctype(else_e)) {
            (Some(then_ct), Some(else_ct)) if then_ct.is_integer() && else_ct.is_integer() => {
                shared_const_eval::conditional_integer_value(
                    value,
                    &self.infer_expr_ctype(live)?,
                    &then_ct,
                    &else_ct,
                )
            }
            (Some(then_ct), Some(else_ct))
                if (then_ct.is_integer() || then_ct.is_floating())
                    && (else_ct.is_integer() || else_ct.is_floating()) =>
            {
                let common_ct = CType::usual_arithmetic_conversion(&then_ct, &else_ct);
                let live_ct = self
                    .lookup_expr_type(live)
                    .or_else(|| self.infer_expr_ctype(live));
                if common_ct.is_floating() {
                    if let Some(arm) = live_ct.as_ref().filter(|ct| ct.is_integer()) {
                        return self.integer_arm_to_floating(&value, arm, &common_ct);
                    }
                }
                match common_ct {
                    CType::Double => match value {
                        IrConst::F32(f) => Some(IrConst::F64(f as f64)),
                        other => Some(other),
                    },
                    CType::LongDouble => match value {
                        IrConst::F32(f) => Some(IrConst::long_double(f as f64)),
                        IrConst::F64(f) => Some(IrConst::long_double(f)),
                        other => Some(other),
                    },
                    _ => Some(value),
                }
            }
            _ => Some(value),
        }
    }

    /// A compile-time builtin call in a constant expression; `None` for any
    /// other call (and for a builtin whose value is not yet known).
    fn eval_call_const(&self, func: &Expr, args: &[Expr]) -> Option<IrConst> {
        let Expr::Identifier(name, _) = func else {
            return None;
        };
        match name.as_str() {
            "__builtin_classify_type" => {
                // The argument is not evaluated; a function designator or
                // array decays (`CType::gcc_type_class`).
                let class = match args.first() {
                    Some(arg) => self.infer_expr_ctype(arg)?.gcc_type_class(),
                    None => 0,
                };
                Some(IrConst::I64(class))
            }
            "__builtin_choose_expr" if args.len() >= 3 => {
                let cond = self.eval_required_constant(&args[0])?;
                self.eval_const_expr(if cond.is_nonzero() {
                    &args[1]
                } else {
                    &args[2]
                })
            }
            "__builtin_constant_p" => self
                .constant_query_is_builtin()
                .then(|| self.eval_builtin_constant_p(args.first()?))
                .flatten(),
            "__builtin_assoc_barrier" if args.len() == 1 => self.eval_const_expr(&args[0]),
            "__builtin_counted_by_ref" if args.len() == 1 => {
                if self
                    .type_checker()
                    .infer_counted_by_target(&args[0])
                    .is_none()
                {
                    Some(IrConst::I64(0))
                } else {
                    None
                }
            }
            name if crate::frontend::sema::stdbit::is_stdc_bit_builtin(name) => {
                self.eval_stdc_bit_const(name, args)
            }
            name if crate::frontend::sema::gcc16_builtins::is_gcc16_generic_bit_builtin(name) => {
                self.eval_gcc16_generic_bit_const(name, args)
            }
            name if crate::frontend::sema::gcc16_builtins::is_gcc16_bswap_bitrev_builtin(name) => {
                self.eval_gcc16_bswap_bitrev_const(name, args)
            }
            _ => {
                if !self.fold_as_library_function(name) {
                    return None;
                }
                let class_arg = if name == "__builtin_fpclassify" {
                    args.get(5)
                } else {
                    args.first()
                };
                if let Some(arg) = class_arg
                    && let Some(ct) = self.const_ctype(arg)
                    && ct.is_half_float()
                    && let Some(res) = shared_const_eval::eval_half_fpclassify_builtin(
                        name.as_str(),
                        args,
                        &ct,
                        &|e| self.eval_const_expr(e),
                    )
                {
                    return Some(res);
                }
                shared_const_eval::eval_builtin_call_with_mode(
                    name.as_str(),
                    args,
                    &|e| {
                        let v = self.eval_const_expr(e)?;
                        let ct = self.const_ctype(e);
                        Some(shared_const_eval::widen_half_const_for_builtin(
                            name.as_str(),
                            v,
                            ct.as_ref(),
                        ))
                    },
                    self.builtin_policy.may_assume(name.as_str()),
                )
            }
        }
    }

    fn eval_alignof_expr_const(&self, inner_expr: &Expr, preferred: bool) -> Option<IrConst> {
        if let Expr::Identifier(name, _) = inner_expr {
            if let Some(sym) = self.symbols.lookup(name) {
                let layouts = self.types.borrow_struct_layouts();
                let natural = sym.type_align.unwrap_or_else(|| {
                    if preferred {
                        sym.ty.preferred_align_ctx(&*layouts)
                    } else {
                        sym.ty.align_ctx(&*layouts)
                    }
                });
                if sym.type_align.is_some() || sym.explicit_alignment.is_some() {
                    let explicit = sym.explicit_alignment.unwrap_or(0);
                    return Some(IrConst::I64(natural.max(explicit) as i64));
                }
            }
        }
        let ctype = self.infer_expr_ctype(inner_expr)?;
        let layouts = self.types.borrow_struct_layouts();
        let align = if preferred {
            ctype.preferred_align_ctx(&*layouts)
        } else {
            ctype.align_ctx(&*layouts)
        };
        Some(IrConst::I64(align as i64))
    }

    fn eval_stdc_bit_const(&self, name: &str, args: &[Expr]) -> Option<IrConst> {
        use crate::frontend::sema::stdbit;
        let expected_arity = stdbit::stdc_bit_arity(name)?;
        if args.len() != expected_arity {
            return None;
        }
        let arg0_ct = self
            .lookup_expr_type(&args[0])
            .or_else(|| self.infer_expr_ctype(&args[0]))?;
        let width = stdbit::stdc_bit_width_of_ctype(&arg0_ct)?;
        let c0 = self.eval_const_expr(&args[0])?;
        let raw_val = match c0 {
            IrConst::I128(v) => v as u128,
            other => other.to_u64()? as u128,
        };
        let rotate_cnt = if expected_arity == 2 {
            let c1 = self.eval_const_expr(&args[1])?;
            let arg1_unsigned = self
                .lookup_expr_type(&args[1])
                .or_else(|| self.infer_expr_ctype(&args[1]))
                .is_some_and(|ct| ct.is_unsigned());
            Some(match (c1, arg1_unsigned) {
                (IrConst::I128(v), true) => (v as u128) as i128,
                (IrConst::I128(v), false) => v,
                (other, true) => other.to_u64()? as i128,
                (other, false) => other.to_i64()? as i128,
            })
        } else {
            None
        };
        let res = stdbit::eval_stdc_bit_builtin(name, raw_val, rotate_cnt, width)?;
        if width > 64 && stdbit::stdc_bit_returns_arg_type(name) {
            Some(IrConst::I128(res as i128))
        } else {
            Some(IrConst::I64(res as i64))
        }
    }

    fn eval_gcc16_generic_bit_const(&self, name: &str, args: &[Expr]) -> Option<IrConst> {
        use crate::frontend::sema::gcc16_builtins;
        if args.is_empty()
            || args.len() > 2
            || (args.len() == 2 && !gcc16_builtins::generic_bit_allows_fallback(name))
        {
            return None;
        }
        let arg0_ct = self
            .lookup_expr_type(&args[0])
            .or_else(|| self.infer_expr_ctype(&args[0]))?
            .decayed_value_ctype();
        let width = gcc16_builtins::validate_generic_bit_arg0(name, &arg0_ct).ok()?;
        let c0 = self.eval_const_expr(&args[0])?;
        let raw_val = match c0 {
            IrConst::I128(v) => v as u128,
            other => other.to_u64()? as u128,
        };
        let fb = if args.len() == 2 {
            let arg1_ct = self
                .lookup_expr_type(&args[1])
                .or_else(|| self.infer_expr_ctype(&args[1]))?
                .decayed_value_ctype();
            gcc16_builtins::validate_generic_bit_fallback_arg(name, &arg1_ct).ok()?;
            Some(self.eval_const_expr(&args[1])?.to_i64()?)
        } else {
            None
        };
        let res = gcc16_builtins::eval_generic_bit_builtin(name, raw_val, fb, width)?;
        Some(IrConst::I64(res))
    }

    fn eval_gcc16_bswap_bitrev_const(&self, name: &str, args: &[Expr]) -> Option<IrConst> {
        use crate::frontend::sema::gcc16_builtins;
        if gcc16_builtins::rotate_builtin_info(name).is_some() {
            if args.len() != 2 {
                return None;
            }
            let v0 = self.eval_const_expr(&args[0])?.to_u64()?;
            let v1 = self.eval_const_expr(&args[1])?.to_u64()?;
            let out = gcc16_builtins::eval_fixed_rotate(name, v0, v1)?;
            return Some(IrConst::I64(out as i64));
        }
        if args.len() != 1 {
            return None;
        }
        let c0 = self.eval_const_expr(&args[0])?;
        let raw_val = match c0 {
            IrConst::I128(v) => v as u128,
            other => other.to_u64()? as u128,
        };
        let out = gcc16_builtins::eval_bswap_or_bitrev(name, raw_val)?;
        if name == "__builtin_bswap128" {
            Some(IrConst::I128(out as i128))
        } else {
            Some(IrConst::I64(out as i64))
        }
    }

    fn eval_bit_cast_const(&self, target_spec: &TypeSpecifier, src_expr: &Expr) -> Option<IrConst> {
        let dst_ct = self.type_spec_to_ctype(target_spec);
        let src_ct = self
            .lookup_expr_type(src_expr)
            .or_else(|| self.infer_expr_ctype(src_expr))?
            .decayed_value_ctype();
        let sz = {
            let layouts = self.types.borrow_struct_layouts();
            let d_sz = dst_ct.size_ctx(&*layouts);
            let s_sz = src_ct.size_ctx(&*layouts);
            if d_sz == 0 || d_sz > 16 || d_sz != s_sz {
                return None;
            }
            d_sz
        };
        let c = self.eval_const_expr(src_expr)?;
        let mut bytes = [0u8; 16];
        match (&src_ct, c) {
            (CType::Float, IrConst::F32(f)) => {
                bytes[..4].copy_from_slice(&f.to_bits().to_le_bytes())
            }
            (CType::Float, IrConst::F64(d)) => {
                bytes[..4].copy_from_slice(&(d as f32).to_bits().to_le_bytes());
            }
            (CType::Double, IrConst::F64(d)) => {
                bytes[..8].copy_from_slice(&d.to_bits().to_le_bytes())
            }
            (CType::Double, IrConst::F32(f)) => {
                bytes[..8].copy_from_slice(&(f as f64).to_bits().to_le_bytes());
            }
            (ct, IrConst::I128(v)) if ct.is_integer() => bytes.copy_from_slice(&v.to_le_bytes()),
            (ct, other) if ct.is_integer() => {
                bytes.copy_from_slice(&(other.to_u64()? as u128).to_le_bytes());
            }
            _ => return None,
        }
        match dst_ct {
            CType::Float => Some(IrConst::F32(f32::from_bits(u32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])))),
            CType::Double => Some(IrConst::F64(f64::from_bits(u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])))),
            CType::Bool => None,
            ct if ct.is_integer() => {
                let raw = u128::from_le_bytes(bytes);
                if sz == 16 {
                    Some(IrConst::I128(raw as i128))
                } else if ct.is_signed() {
                    let shift = 64 - (sz * 8);
                    let sext = ((raw as u64 as i64) << shift) >> shift;
                    Some(IrConst::I64(sext))
                } else {
                    let mask = if sz == 8 {
                        u64::MAX
                    } else {
                        (1u64 << (sz * 8)) - 1
                    };
                    Some(IrConst::I64(((raw as u64) & mask) as i64))
                }
            }
            _ => None,
        }
    }

    fn eval_constexpr_cl_path(
        &self,
        ts: &TypeSpecifier,
        init: &crate::frontend::parser::ast::Initializer,
        path: &str,
    ) -> Option<IrConst> {
        use crate::frontend::parser::ast::{Designator, Initializer};
        let ct = self.type_spec_to_ctype(ts);
        if path.is_empty() {
            return match init {
                Initializer::Expr(e) => self.eval_const_expr(e),
                Initializer::List(items) => match items.first() {
                    Some(it) if it.designators.is_empty() => match &it.init {
                        Initializer::Expr(e) => self.eval_const_expr(e),
                        _ => None,
                    },
                    None => Some(IrConst::I64(0)),
                    _ => None,
                },
            };
        }
        let mut cur_ct = ct;
        let mut cur_init = init;
        for seg in path.trim_start_matches('.').split('.') {
            let (CType::Struct(key) | CType::Union(key)) = &cur_ct else {
                return None;
            };
            let field_info = {
                let layouts = self.types.borrow_struct_layouts();
                let layout = layouts.get(key.as_ref())?;
                let pos = layout.fields.iter().position(|f| f.name == seg)?;
                (pos, layout.fields[pos].ty.clone())
            };
            let Initializer::List(items) = cur_init else {
                return None;
            };
            let mut cursor = 0usize;
            let mut matched: Option<&Initializer> = None;
            for item in items {
                if let Some(Designator::Field(fname)) = item.designators.first() {
                    let layouts = self.types.borrow_struct_layouts();
                    if let Some(layout) = layouts.get(key.as_ref()) {
                        if let Some(p) = layout.fields.iter().position(|f| f.name == *fname) {
                            cursor = p;
                        }
                    }
                }
                if cursor == field_info.0 {
                    matched = Some(&item.init);
                }
                cursor += 1;
            }
            match matched {
                Some(next_init) => {
                    cur_ct = field_info.1;
                    cur_init = next_init;
                }
                None => return Some(IrConst::I64(0)),
            }
        }
        match cur_init {
            Initializer::Expr(e) => self.eval_const_expr(e),
            Initializer::List(items) if items.is_empty() => Some(IrConst::I64(0)),
            _ => None,
        }
    }

    /// Whether a call spelled `name` denotes the *library* function of that name,
    /// which is the only thing the shared builtin fold table speaks for.
    ///
    /// The table answers for `strlen`, `memcmp`, `abs`, ... the library function;
    /// when the identifier denotes something else that shares the basename, the
    /// folded value and the emitted call disagree, and the disagreement is silent
    /// (measured: a file-scope `size_t (*strlen)(const char *)` object turned
    /// `strlen("abc")` into the constant 3 instead of a call through the object,
    /// and a GNU nested function named `strlen` was folded away entirely; gcc
    /// 14.2 calls the object and the nested function respectively).
    ///
    /// By what the innermost visible declaration of `name` is:
    ///
    /// * nothing visible: an ordinary library call, so fold.
    /// * a function: fold only at file scope (`lookup_depth == 0`). A block-scope
    ///   function declaration of a library name is either a redundant prototype
    ///   (folding is harmless) or a GNU nested function *definition* (folding is
    ///   wrong). Telling them apart means scanning `functions` for mangled
    ///   `parent.name` keys, which is quadratic in the number of functions, so
    ///   the depth rule declines both -- the safe answer, and the one that
    ///   matches gcc on every measured cell of the shadowing matrix.
    /// * anything else (an object, a typedef, an enumerator): that declaration
    ///   shadows the library name (C11 6.2.1p4), so do not fold.
    ///
    /// `__builtin_*` spellings are unaffected: a shadowing declaration carries
    /// the bare basename, so the lookup below never matches the prefixed name,
    /// and `eval_builtin_call_with_mode` keeps its own rule that the compiler's
    /// interface stays foldable when bare spellings are withdrawn.
    fn fold_as_library_function(&self, name: &str) -> bool {
        library_call_is_foldable(
            self.symbols
                .lookup(name)
                .map(|symbol| matches!(symbol.ty, CType::Function(_))),
            self.symbols.lookup_depth(name),
        )
    }

    /// A query name can be a local function-pointer object or GNU nested
    /// function. Those calls evaluate their arguments and must not acquire a
    /// constant result (or permission to drop effects) from the spelling.
    /// A linked prototype alone does not withdraw the compiler interface.
    fn constant_query_is_builtin(&self) -> bool {
        let name = "__builtin_constant_p";
        match self.symbols.lookup(name) {
            None => true,
            Some(symbol) => {
                matches!(symbol.ty, CType::Function(_))
                    && self
                        .symbols
                        .diagnostic_binding(name)
                        .is_none_or(|(_, binding)| binding.linked)
                    && !self
                        .functions
                        .get(name)
                        .is_some_and(|function| function.is_defined)
            }
        }
    }

    /// `__builtin_constant_p(arg)`: 1 once proven, 0 where the answer can no
    /// longer change, `None` while later folding may still prove it.
    fn eval_builtin_constant_p(&self, arg: &Expr) -> Option<IrConst> {
        let cast_is_nop = |target: &TypeSpecifier| {
            let ty = self.type_spec_to_ctype(target);
            matches!(ty, CType::Pointer(..))
                || (ty.is_integer() && ty.size() == crate::common::types::target_ptr_size())
        };
        // The query asks about a VALUE, not the source form of its operand.
        // In particular constant_p(x * 0) is 1 while x * 0 itself must still
        // produce a source-level boolean warning. Never inherit a diagnostic
        // evaluator's ban on value identities into this unevaluated operand.
        let input = Self {
            builtin_policy: self.builtin_policy.clone(),
            proof_mode: ConstantProofMode::Value {
                fold_query_objects: self.fold_query_objects(),
            },
            // Ordinary initializer-value caches include plain const objects.
            // They are NOT evidence that a query may use such an object at O0
            // or file scope. Reuse them only in the object-folding context.
            const_values: self
                .fold_query_objects()
                .then_some(self.const_values)
                .flatten(),
            not_const: None,
            named_constants_only: !self.fold_query_objects(),
            ..*self
        };
        if input.eval_const_expr(arg).is_some()
            || shared_const_eval::is_string_literal_address(arg, &cast_is_nop, &|e| {
                input.eval_const_expr(e)
            })
        {
            return Some(IrConst::I32(1));
        }
        // A file-scope object's value is never a compile-time
        // constant. Resolve this negative answer even in a
        // required integer-constant-expression context (global
        // initializer / __builtin_choose_expr). Parameters and
        // locals remain deferred so inlining/propagation may
        // prove them constant later.
        if self.folding_initializer
            || self.constant_query_has_effects(arg)
            || matches!(arg, Expr::Identifier(id, _) if self.symbols.lookup_depth(id) == Some(0))
        {
            return Some(IrConst::I32(0));
        }
        // The same for a block-scope object with static
        // storage (a static local): GCC 16.2 answers 0 for
        // any object address, and the kernel's
        // PIN_GROUP(.mode = __builtin_choose_expr(
        // __builtin_constant_p((m)), (m), 0)) needs the 0
        // when `m` is a static-local pin array.
        if matches!(arg, Expr::Identifier(id, _) if
            self.symbols.lookup(id).is_some()
                && !self.symbols.is_automatic_object(id))
        {
            return Some(IrConst::I32(0));
        }
        None
    }

    fn fold_query_objects(&self) -> bool {
        match self.proof_mode {
            ConstantProofMode::Value { fold_query_objects }
            | ConstantProofMode::Diagnostic {
                fold_query_objects, ..
            } => fold_query_objects,
        }
    }

    /// Prove that a query cannot become constant, rather than treating every
    /// unknown as zero. Query operands are unevaluated, but a volatile/atomic
    /// read or an effectful call still makes constant_p answer zero. Calls
    /// declared pure/const and unresolved builtin folds stay deferred.
    fn constant_query_has_effects(&self, expr: &Expr) -> bool {
        match expr {
            Expr::FunctionCall(callee, args, _) => {
                let Expr::Identifier(name, _) = &**callee else {
                    return true;
                };
                if name == "__builtin_constant_p" && self.constant_query_is_builtin() {
                    return false;
                }
                if name == "__builtin_choose_expr"
                    && args.len() == 3
                    && self.symbols.lookup(name).is_none()
                {
                    return self.eval_required_constant(&args[0]).is_some_and(|c| {
                        self.constant_query_has_effects(&args[if c.is_nonzero() { 1 } else { 2 }])
                    });
                }
                if args.iter().any(|a| self.constant_query_has_effects(a)) {
                    return true;
                }
                let object = self
                    .symbols
                    .lookup(name)
                    .is_some_and(|s| !matches!(s.ty, CType::Function(_)));
                if object {
                    return true;
                }
                let entity = self.call_entities.and_then(|m| m.get(&expr.id()));
                if entity.is_none()
                    && self
                        .symbols
                        .diagnostic_binding(name)
                        .is_some_and(|(_, b)| !b.linked)
                {
                    return false; // A nested entity not yet captured: defer.
                }
                if let Some(info) = self
                    .functions
                    .get(entity.map_or(name.as_str(), String::as_str))
                {
                    return !info.is_pure;
                }
                // Unknown intrinsic effects are not a proof of nonconstancy.
                !super::builtins::is_builtin(name)
            }
            Expr::Assign(..)
            | Expr::CompoundAssign(..)
            | Expr::PostfixOp(..)
            | Expr::UnaryOp(UnaryOp::PreInc | UnaryOp::PreDec, ..)
            | Expr::VaArg(..) => true,
            Expr::Identifier(..)
            | Expr::Deref(..)
            | Expr::MemberAccess(..)
            | Expr::PointerMemberAccess(..)
            | Expr::ArraySubscript(..)
                if self
                    .type_checker()
                    .lvalue_object_cvr(expr)
                    .is_some_and(|q| q & (PtrQuals::VOLATILE | PtrQuals::ATOMIC) != 0) =>
            {
                true
            }
            Expr::Sizeof(..)
            | Expr::Alignof(..)
            | Expr::AlignofExpr(..)
            | Expr::GnuAlignof(..)
            | Expr::GnuAlignofExpr(..)
            | Expr::AddressOf(..) => false,
            _ => {
                let mut effects = false;
                expr.for_each_child(&mut |e| effects |= self.constant_query_has_effects(e));
                effects
            }
        }
    }

    /// Evaluate the offsetof pattern: &((type*)0)->member
    /// Also handles nested member access like &((type*)0)->data.x
    fn eval_offsetof_pattern(&self, expr: &Expr) -> Option<IrConst> {
        let (offset, _ty) = self.eval_offsetof_pattern_with_type(expr)?;
        Some(IrConst::I64(offset as i64))
    }

    /// Evaluate an offsetof sub-expression, returning both the accumulated byte offset
    /// and the CType of the resulting expression (needed for chained member access).
    fn eval_offsetof_pattern_with_type(&self, expr: &Expr) -> Option<(usize, CType)> {
        match expr {
            Expr::PointerMemberAccess(base, field_name, _) => {
                let (layout, base_offset) = self.offsetof_base_layout(base)?;
                let (field_offset, field_ty) =
                    layout.field_offset(field_name, &*self.types.borrow_struct_layouts())?;
                Some((base_offset + field_offset, field_ty))
            }
            Expr::MemberAccess(base, field_name, _) => {
                // First try: base is *((type*)0) (deref pattern)
                if let Expr::Deref(inner, _) = base.as_ref() {
                    let (layout, base_offset) = self.offsetof_base_layout(inner)?;
                    let (field_offset, field_ty) =
                        layout.field_offset(field_name, &*self.types.borrow_struct_layouts())?;
                    return Some((base_offset + field_offset, field_ty));
                }
                // Second try: base is itself an offsetof sub-expression (chained access)
                // e.g., ((type*)0)->data.x where base = ((type*)0)->data
                let (base_offset, base_type) = self.eval_offsetof_pattern_with_type(base)?;
                let struct_key = match &base_type {
                    CType::Struct(key) | CType::Union(key) => key.clone(),
                    _ => return None,
                };
                let layouts = self.types.borrow_struct_layouts();
                let layout = layouts.get(&*struct_key)?;
                let (field_offset, field_ty) = layout.field_offset(field_name, &*layouts)?;
                Some((base_offset + field_offset, field_ty))
            }
            Expr::ArraySubscript(base, index, _) => {
                let (base_offset, base_type) = self.eval_offsetof_pattern_with_type(base)?;
                let idx_val = self.eval_const_expr(index)?;
                let idx = idx_val.to_i64()?;
                let elem_size = match &base_type {
                    CType::Array(elem, _) => elem.size_ctx(&*self.types.borrow_struct_layouts()),
                    _ => return None,
                };
                let elem_ty = match &base_type {
                    CType::Array(elem, _) => (**elem).clone(),
                    _ => return None,
                };
                Some((
                    (base_offset as i64 + idx * elem_size as i64) as usize,
                    elem_ty,
                ))
            }
            _ => None,
        }
    }

    /// The record layout and starting offset behind the null-pointer base of
    /// an offsetof pattern (`((T *)0)->m`, `(*(T *)0).m`).
    ///
    /// The record is taken from the type sema recorded for `base` when it
    /// analyzed the expression: the pointee of `->`'s operand is by definition
    /// the record accessed. That is the only way to reach an anonymous record
    /// (`offsetof(struct { char c; int i; }, i)`): its specifier has no tag,
    /// and its layout was registered under the `__anon_struct_N` key minted
    /// when the type checker resolved that very cast. The specifier is the
    /// fallback for an evaluator constructed without the annotation map.
    fn offsetof_base_layout(&self, base: &Expr) -> Option<(crate::common::types::RcLayout, usize)> {
        let (type_spec, base_offset) = self.extract_null_pointer_cast_with_offset(base)?;
        let annotated = match self.lookup_expr_type(base) {
            Some(CType::Pointer(pointee, _)) => match &*pointee {
                CType::Struct(key) | CType::Union(key) => {
                    self.types.borrow_struct_layouts().get(&**key).cloned()
                }
                _ => None,
            },
            _ => None,
        };
        let layout = match annotated {
            Some(layout) => layout,
            None => self.get_struct_layout_for_type(&type_spec)?,
        };
        Some((layout, base_offset))
    }

    /// Extract the struct type from a (type*)0 pattern.
    fn extract_null_pointer_cast_with_offset(&self, expr: &Expr) -> Option<(TypeSpecifier, usize)> {
        match expr {
            Expr::Cast(type_spec, inner, _, _) => {
                if let TypeSpecifier::Pointer(inner_ts, _) = type_spec {
                    if const_arith::is_zero_expr(inner) {
                        return Some((*inner_ts.clone(), 0));
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Get the struct layout for a type specifier.
    fn get_struct_layout_for_type(
        &self,
        type_spec: &TypeSpecifier,
    ) -> Option<crate::common::types::RcLayout> {
        let ctype = self.type_spec_to_ctype(type_spec);
        match &ctype {
            CType::Struct(key) | CType::Union(key) => {
                self.types.borrow_struct_layouts().get(&**key).cloned()
            }
            _ => None,
        }
    }

    /// Check if two CTypes are compatible (for __builtin_types_compatible_p).
    fn ctypes_compatible(&self, t1: &CType, t2: &CType) -> bool {
        // ONE definition, shared with the lowering: see
        // `crate::common::types::ctypes_compatible`.  The copy that used to live
        // here and the copy in the lowering disagreed on function types (this
        // one ignored parameter names, the lowering's did not), so the same
        // predicate answered 1 in sema and 0 in the object.
        crate::common::types::ctypes_compatible(t1, t2)
    }

    // === Type helper methods ===

    /// Look up the pre-annotated CType for an expression from sema's expr_types map.
    /// This is O(1) and preserves signedness information (e.g. unsigned int from a cast).
    fn lookup_expr_type(&self, expr: &Expr) -> Option<CType> {
        self.expr_types.and_then(|m| m.get(&expr.id()).cloned())
    }

    /// Derive a CType from an IrConst value.
    /// This is O(1) and avoids the potentially exponential infer_expr_ctype()
    /// when we already have the evaluated constant value.
    /// Note: This loses signedness info -- IrConst::I64 always maps to signed Long.
    fn ctype_from_ir_const(c: &IrConst) -> Option<CType> {
        match c {
            IrConst::I8(_) => Some(CType::Char),
            IrConst::I16(_) => Some(CType::Short),
            IrConst::I32(_) => Some(CType::Int),
            IrConst::I64(_) => Some(CType::Long),
            IrConst::I128(_) => Some(CType::Int128),
            IrConst::F32(_) => Some(CType::Float),
            IrConst::F64(_) => Some(CType::Double),
            IrConst::D32(_) => Some(CType::Decimal32),
            IrConst::D64(_) => Some(CType::Decimal64),
            IrConst::LongDouble(..) => Some(CType::LongDouble),
            IrConst::Zero => Some(CType::Int),
        }
    }

    /// Convert a TypeSpecifier to CType using sema's canonical type resolution.
    fn type_spec_to_ctype(&self, spec: &TypeSpecifier) -> CType {
        self.ctype_from_type_spec(spec)
    }

    /// Infer the CType of an expression using ExprTypeChecker.
    fn type_checker(&self) -> super::type_checker::ExprTypeChecker<'_> {
        super::type_checker::ExprTypeChecker {
            symbols: self.symbols,
            types: self.types,
            functions: self.functions,
            expr_types: self.expr_types,
            builtin_policy: self.builtin_policy.clone(),
            pre_c99: self.pre_c99,
            fold_query_objects: self.fold_query_objects(),
            param_overlay: self.param_overlay,
        }
    }

    fn infer_expr_ctype(&self, expr: &Expr) -> Option<CType> {
        // Pre-computed type map first, AST-level inference second -- the same
        // resolution order `operand_size_for_unary` documents.  Consulting the
        // bottom-up walk's map is O(1) per node and turns the deep right-nested
        // conditional fold (gcc.c-torture class `1 ? 1 ? ... : 2 : 2`) from
        // quadratic to linear: each Conditional arm is a whole subtree whose
        // type recomputation per nesting level was measured at 50.5 s for
        // depth 8000 vs 2.7 s for depth 2000 (depth^2.1) before this lookup.
        self.lookup_expr_type(expr)
            .or_else(|| self.type_checker().infer_expr_ctype(expr))
    }

    /// Get the size in bytes for a CType.
    fn ctype_size(&self, ctype: &CType) -> usize {
        ctype.size_ctx(&*self.types.borrow_struct_layouts())
    }

    /// Size in bytes of `inner`'s type, when a type is known.
    ///
    /// This is the width a unary `-`/`~` fold must reduce to (C11
    /// 6.3.1.3p2). Both constant folders ask this of the same operand, so
    /// the resolution order is spelled once, here: the sema type map
    /// first, then AST-level inference -- the same order every cast path
    /// in this file uses.
    fn operand_size_for_unary(&self, inner: &Expr) -> Option<usize> {
        self.lookup_expr_type(inner)
            .or_else(|| self.infer_expr_ctype(inner))
            .map(|ct| self.ctype_size(&ct))
    }

    /// Check if an expression has an unsigned type, using the expr_types cache
    /// or falling back to type inference from the AST structure.
    fn is_expr_unsigned(&self, expr: &Expr) -> bool {
        // First try the pre-annotated type from sema
        if let Some(ctype) = self.lookup_expr_type(expr) {
            return ctype.is_unsigned();
        }
        // For cast expressions, check the target type directly
        if let Expr::Cast(target_type, _, _, _) = expr {
            let ctype = self.type_spec_to_ctype(target_type);
            return ctype.is_unsigned();
        }
        // Fall back to type inference
        if let Some(ctype) = self.infer_expr_ctype(expr) {
            return ctype.is_unsigned();
        }
        false
    }

    /// The C type of a constant operand, for value-dependent folding.
    fn const_ctype(&self, expr: &Expr) -> Option<CType> {
        self.lookup_expr_type(expr)
            .or_else(|| self.infer_expr_ctype(expr))
    }

    /// The truth value of a folded constant (C11 6.3.1.2: `!= 0`), decided by
    /// its C type: the I128 carrier of -0.0Q or -0.0DL is false, a NaN true.
    fn const_truth(&self, val: &IrConst, expr: &Expr) -> bool {
        shared_const_eval::const_truth(val, self.const_ctype(expr).as_ref())
    }

    /// The integer arm of a conditional whose common type is floating, in
    /// that type (C11 6.5.15p5): the whole integer, read by the signedness
    /// of the arm's own type, rounded once.  `1 ? -1 : 1.0` is -1.0 and
    /// `1 ? 0xffffffffffffffffUL : 1.0f` is 2^64, the carrier's -1 or not.
    fn integer_arm_to_floating(
        &self,
        value: &IrConst,
        arm: &CType,
        common: &CType,
    ) -> Option<IrConst> {
        let integer = match value {
            IrConst::I128(v) => *v,
            other => i128::from(other.to_i64()?),
        };
        let (integer, unsigned) = if arm.is_unsigned() {
            // The bits of the arm's type are its value.
            match self.ctype_size(arm) * 8 {
                bits @ 1..=127 => (integer & ((1i128 << bits) - 1), false),
                _ => (integer, true),
            }
        } else {
            (integer, false)
        };
        self.integer_const_to_ctype(integer, unsigned, common)
    }

    /// The constant an integer converts to in the type `target`: `_Bool` by
    /// value (C11 6.3.1.2), an integer or pointer type by its low bits
    /// (6.3.1.3), a floating type by one rounding to nearest (6.3.1.4p2).
    ///
    /// `value` is the integer. `unsigned` says that its top bit, when set,
    /// is a value bit of an `unsigned __int128` and not a sign.
    ///
    /// A floating target takes the whole integer: nothing is cut to the
    /// target's width first. The width of a `float` says nothing about the
    /// integers it holds, and cutting made `(float)-1` the conversion of
    /// 0xffffffff (4294967296.0f, so `(float)-1 > 0` was 1) and
    /// `(float)0x100000001LL` 1.0f. Floating targets are matched by type,
    /// not by size: a `long double` has 12 bytes on i686, where a cast to
    /// it was not a constant at all.
    ///
    /// `None` for every other target: a complex, decimal, vector or
    /// aggregate type has no integer carrier, and one with the size of an
    /// integer type is not that integer (`(float _Complex)1` is not the
    /// eight bytes of 1).
    ///
    /// For unsigned sub-int types (UChar, UShort) the value is stored
    /// zero-extended in IrConst::I32 rather than I8/I16, because IrConst
    /// only has signed I8/I16 variants: `(unsigned short)(-1)` as `I16(-1)`
    /// would read back as -1 instead of 65535 through `to_i64()`, and
    /// `(unsigned short)(-1) << 1` would be -2 instead of 131070. An
    /// unsigned 32-bit value is stored zero-extended in I64 for the same
    /// reason.
    fn integer_const_to_ctype(
        &self,
        value: i128,
        unsigned: bool,
        target: &CType,
    ) -> Option<IrConst> {
        let low = value as u64;
        Some(match target {
            // Truth is a property of the whole value: `(_Bool)256` and
            // `(_Bool)((unsigned __int128)1 << 100)` are 1.
            CType::Bool => shared_const_eval::c_bool_const_i128(value),
            CType::Float if unsigned => IrConst::F32(value as u128 as f32),
            CType::Float => IrConst::F32(value as f32),
            CType::Double if unsigned => IrConst::F64(value as u128 as f64),
            CType::Double => IrConst::F64(value as f64),
            CType::LongDouble if unsigned => IrConst::long_double_from_u128(value as u128),
            CType::LongDouble => IrConst::long_double_from_i128(value),
            CType::Int128 | CType::UInt128 => IrConst::I128(value),
            _ if target.is_integer()
                || target.is_pointer_like()
                || matches!(target, CType::NullPtr) =>
            {
                let signed = !target.is_unsigned() && !target.is_pointer_like();
                match (self.ctype_size(target), signed) {
                    (1, true) => IrConst::I8(low as i8),
                    (1, false) => IrConst::I32(i32::from(low as u8)),
                    (2, true) => IrConst::I16(low as i16),
                    (2, false) => IrConst::I32(i32::from(low as u16)),
                    (4, true) => IrConst::I32(low as i32),
                    (4, false) => IrConst::I64(i64::from(low as u32)),
                    (8, _) => IrConst::I64(low as i64),
                    _ => return None,
                }
            }
            _ => return None,
        })
    }

    /// The enum a specifier names: a body's own values, else the completed
    /// definition visible in this lexical scope (the analyzer's
    /// `resolve_enum` rule). Size, alignment and every integer property follow
    /// from it through `EnumType::compatible_ctype`.
    fn resolve_enum_type(
        &self,
        name: &Option<String>,
        variants: &Option<Vec<crate::frontend::parser::ast::EnumVariant>>,
        is_packed: bool,
        underlying: Option<&TypeSpecifier>,
    ) -> crate::common::types::EnumType {
        crate::common::type_builder::enum_type_of(
            name,
            variants,
            is_packed,
            name.as_ref().and_then(|tag| self.types.enum_types.get(tag)),
            underlying.map(|u| self.ctype_from_type_spec(u)),
            |v| {
                v.value
                    .as_ref()
                    .and_then(|e| self.eval_const_expr(e))
                    .and_then(|c| c.to_i64())
            },
        )
    }

    /// Compute sizeof for a type specifier.
    /// Returns None if the type cannot be sized (e.g., typeof(expr) without expr type info).
    fn sizeof_type_spec(&self, spec: &TypeSpecifier) -> Option<usize> {
        use crate::common::types::target_ptr_size;
        let ptr_sz = target_ptr_size();
        match spec {
            TypeSpecifier::Void => Some(0),
            TypeSpecifier::Char
            | TypeSpecifier::SignedChar
            | TypeSpecifier::UnsignedChar
            | TypeSpecifier::PlainUnsignedChar => Some(1),
            TypeSpecifier::Short | TypeSpecifier::UnsignedShort => Some(2),
            TypeSpecifier::Int
            | TypeSpecifier::UnsignedInt
            | TypeSpecifier::Signed
            | TypeSpecifier::Unsigned => Some(4),
            TypeSpecifier::Long | TypeSpecifier::UnsignedLong => Some(ptr_sz),
            TypeSpecifier::LongLong | TypeSpecifier::UnsignedLongLong => Some(8),
            TypeSpecifier::Int128 | TypeSpecifier::UnsignedInt128 => Some(16),
            TypeSpecifier::Float16 | TypeSpecifier::BFloat16 => Some(2),
            TypeSpecifier::Float => Some(4),
            TypeSpecifier::Double => Some(8),
            TypeSpecifier::LongDouble => Some(if ptr_sz == 4 { 12 } else { 16 }),
            TypeSpecifier::Bool => Some(1),
            TypeSpecifier::ComplexFloat => Some(8),
            TypeSpecifier::ComplexDouble => Some(16),
            TypeSpecifier::ComplexLongDouble => Some(if ptr_sz == 4 { 24 } else { 32 }),
            TypeSpecifier::Pointer(_, _)
            | TypeSpecifier::FunctionPointer(..)
            | TypeSpecifier::NullPtrT => Some(ptr_sz),
            TypeSpecifier::Array(elem, Some(size)) => {
                let elem_size = self.sizeof_type_spec(elem)?;
                let n = self.eval_const_expr(size)?.to_i64()?;
                Some(elem_size.saturating_mul(n as usize))
            }
            TypeSpecifier::Array(_, None) => Some(ptr_sz), // incomplete array
            TypeSpecifier::Struct(
                tag,
                fields,
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
                _,
            ) => {
                // Look up cached layout for tagged structs
                if let Some(tag) = tag {
                    // Through the alias, not the raw tag: inside a shadowing
                    // scope the tag denotes the inner record, and sizeof has to
                    // report the inner size.
                    let base = format!("struct.{}", tag);
                    let key = self.types.resolve_record_key(&base);
                    if let Some(layout) = self.types.borrow_struct_layouts().get(key.as_ref()) {
                        return Some(layout.size);
                    }
                }
                if let Some(fields) = fields {
                    let struct_fields = self.convert_struct_fields(fields);
                    if !struct_fields.is_empty() {
                        let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                        let mut layout =
                            crate::common::types::StructLayout::for_struct_with_packing(
                                &struct_fields,
                                max_field_align,
                                *pragma_pack,
                                &*self.types.borrow_struct_layouts(),
                                reverse_sso.is_some_and(|v| v),
                            );
                        layout.apply_struct_aligned(*struct_aligned);
                        return Some(layout.size);
                    }
                }
                Some(0)
            }
            TypeSpecifier::Union(
                tag,
                fields,
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
            ) => {
                if let Some(tag) = tag {
                    let base = format!("union.{}", tag);
                    let key = self.types.resolve_record_key(&base);
                    if let Some(layout) = self.types.borrow_struct_layouts().get(key.as_ref()) {
                        return Some(layout.size);
                    }
                }
                if let Some(fields) = fields {
                    let union_fields = self.convert_struct_fields(fields);
                    if !union_fields.is_empty() {
                        let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                        let mut layout = crate::common::types::StructLayout::for_union_with_packing(
                            &union_fields,
                            max_field_align,
                            *pragma_pack,
                            &*self.types.borrow_struct_layouts(),
                            reverse_sso.is_some_and(|v| v),
                        );
                        layout.apply_struct_aligned(*struct_aligned);
                        return Some(layout.size);
                    }
                }
                Some(0)
            }
            TypeSpecifier::Enum(name, variants, is_packed, underlying, _) => Some(
                self.resolve_enum_type(name, variants, *is_packed, underlying.as_deref())
                    .packed_size(),
            ),
            TypeSpecifier::TypedefName(name) => {
                if let Some(ctype) = self.types.typedefs.get(name) {
                    Some(ctype.size_ctx(&*self.types.borrow_struct_layouts()))
                } else {
                    Some(8) // fallback
                }
            }
            TypeSpecifier::TypeofType(inner, _) => self.sizeof_type_spec(inner),
            TypeSpecifier::Typeof(expr, _) => {
                let ctype = self.infer_expr_ctype(expr)?;
                Some(ctype.size_ctx(&*self.types.borrow_struct_layouts()))
            }
            TypeSpecifier::Vector(_, total_bytes) => Some(*total_bytes),
            TypeSpecifier::ExtVector(inner, lanes) => {
                let element = self.ctype_from_type_spec(inner);
                ExtVectorLayout::new(&element, *lanes).map(|layout| layout.storage_size)
            }
            _ => None,
        }
    }

    /// Compute sizeof for an expression via its CType.
    ///
    /// Special cases: string literals are arrays, not pointers, inside sizeof
    /// (C11 6.3.2.1p3: array-to-pointer decay does not apply to sizeof operands).
    fn sizeof_expr(&self, expr: &Expr) -> Option<usize> {
        match expr {
            // "hello" is char[6], not char* -- sizeof gives array size.
            // Use chars().count() because high-byte escape sequences like \xff
            // are stored as multi-byte UTF-8 in the Rust String but represent
            // single bytes in C.
            Expr::StringLiteral(s, _) => return Some(s.chars().count() + 1),
            // L"hello" is wchar_t[6] (int[6] on Linux) -- sizeof gives array size
            Expr::WideStringLiteral(s, _) => return Some((s.chars().count() + 1) * 4),
            // u"hello" is char16_t[6] (unsigned short[6]) -- sizeof gives array size
            Expr::Char16StringLiteral(s, _) => return Some((s.encode_utf16().count() + 1) * 2),
            _ => {}
        }
        let ctype = self.infer_expr_ctype(expr)?;
        Some(ctype.size_ctx(&*self.types.borrow_struct_layouts()))
    }

    fn countof_type_spec(&self, spec: &TypeSpecifier) -> Option<usize> {
        if let TypeSpecifier::Array(_, Some(bound_expr)) = spec {
            return self
                .eval_const_expr(bound_expr)
                .and_then(|c| c.to_i64())
                .and_then(|n| usize::try_from(n).ok());
        }
        match self.ctype_from_type_spec(spec) {
            CType::Array(_, Some(n)) => Some(n),
            _ => None,
        }
    }

    fn countof_expr(&self, expr: &Expr) -> Option<usize> {
        match expr {
            Expr::StringLiteral(s, _) | Expr::WideStringLiteral(s, _) => {
                return Some(s.chars().count() + 1);
            }
            Expr::Char16StringLiteral(s, _) => return Some(s.encode_utf16().count() + 1),
            Expr::Comma(..) | Expr::Conditional(..) | Expr::GnuConditional(..) => return None,
            Expr::CompoundLiteral(TypeSpecifier::Array(_, None), init, _, _) => {
                return match init.as_ref() {
                    crate::frontend::parser::ast::Initializer::List(items)
                        if items.iter().all(|it| it.designators.is_empty()) =>
                    {
                        Some(items.len())
                    }
                    crate::frontend::parser::ast::Initializer::Expr(
                        Expr::StringLiteral(s, _) | Expr::WideStringLiteral(s, _),
                    ) => Some(s.chars().count() + 1),
                    crate::frontend::parser::ast::Initializer::Expr(Expr::Char16StringLiteral(
                        s,
                        _,
                    )) => Some(s.encode_utf16().count() + 1),
                    _ => None,
                };
            }
            _ => {}
        }
        match self.infer_expr_ctype(expr)? {
            CType::Array(_, Some(n)) => Some(n),
            _ => None,
        }
    }

    /// Compute alignof for a type specifier.
    /// C11 `_Alignof(type-name)`: `alignof_type_spec` (GCC TYPE_ALIGN) capped
    /// at `BIGGEST_ALIGNMENT` unless the type is user-aligned — GCC's
    /// `min_align_of_type`; see `CType::c11_alignof_ctx`. Mirrors
    /// `FunctionLowering::c11_alignof_type`.
    fn c11_alignof_type_spec(&self, spec: &TypeSpecifier) -> usize {
        let align = self.alignof_type_spec(spec);
        if align <= crate::common::types::target_biggest_alignment() {
            return align;
        }
        if let TypeSpecifier::TypedefName(name) = spec {
            if self.types.typedef_alignments.contains_key(name) {
                return align;
            }
        }
        let ctype = self.ctype_from_type_spec(spec);
        align.min(ctype.c11_alignof_ctx(&*self.types.borrow_struct_layouts()))
    }

    fn alignof_type_spec(&self, spec: &TypeSpecifier) -> usize {
        use crate::common::types::target_ptr_size;
        let ptr_sz = target_ptr_size();
        match spec {
            TypeSpecifier::Void | TypeSpecifier::Bool => 1,
            TypeSpecifier::Char
            | TypeSpecifier::SignedChar
            | TypeSpecifier::UnsignedChar
            | TypeSpecifier::PlainUnsignedChar => 1,
            TypeSpecifier::Short | TypeSpecifier::UnsignedShort => 2,
            TypeSpecifier::Int
            | TypeSpecifier::UnsignedInt
            | TypeSpecifier::Signed
            | TypeSpecifier::Unsigned => 4,
            TypeSpecifier::Long | TypeSpecifier::UnsignedLong => ptr_sz,
            TypeSpecifier::LongLong | TypeSpecifier::UnsignedLongLong => {
                if ptr_sz == 4 {
                    4
                } else {
                    8
                }
            }
            TypeSpecifier::Int128 | TypeSpecifier::UnsignedInt128 => 16,
            TypeSpecifier::Float16 | TypeSpecifier::BFloat16 => 2,
            TypeSpecifier::Float => 4,
            TypeSpecifier::Double => {
                if ptr_sz == 4 {
                    4
                } else {
                    8
                }
            }
            // On i686, long double is 80-bit x87 aligned to 4 bytes
            TypeSpecifier::LongDouble => {
                if ptr_sz == 4 {
                    4
                } else {
                    16
                }
            }
            TypeSpecifier::ComplexFloat => 4,
            TypeSpecifier::ComplexDouble => {
                if ptr_sz == 4 {
                    4
                } else {
                    8
                }
            }
            TypeSpecifier::ComplexLongDouble => {
                if ptr_sz == 4 {
                    4
                } else {
                    16
                }
            }
            TypeSpecifier::Pointer(_, _)
            | TypeSpecifier::FunctionPointer(..)
            | TypeSpecifier::NullPtrT => ptr_sz,
            TypeSpecifier::Array(elem, _) => self.alignof_type_spec(elem),
            TypeSpecifier::Struct(
                tag,
                fields,
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
                _,
            ) => {
                if let Some(tag) = tag {
                    let base = format!("struct.{}", tag);
                    let key = self.types.resolve_record_key(&base);
                    if let Some(layout) = self.types.borrow_struct_layouts().get(key.as_ref()) {
                        return layout.align;
                    }
                }
                if let Some(fields) = fields {
                    let struct_fields = self.convert_struct_fields(fields);
                    if !struct_fields.is_empty() {
                        let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                        let mut layout =
                            crate::common::types::StructLayout::for_struct_with_packing(
                                &struct_fields,
                                max_field_align,
                                *pragma_pack,
                                &*self.types.borrow_struct_layouts(),
                                reverse_sso.is_some_and(|v| v),
                            );
                        layout.apply_struct_aligned(*struct_aligned);
                        return layout.align;
                    }
                }
                struct_aligned.unwrap_or(1)
            }
            TypeSpecifier::Union(
                tag,
                fields,
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
            ) => {
                if let Some(tag) = tag {
                    let base = format!("union.{}", tag);
                    let key = self.types.resolve_record_key(&base);
                    if let Some(layout) = self.types.borrow_struct_layouts().get(key.as_ref()) {
                        return layout.align;
                    }
                }
                if let Some(fields) = fields {
                    let union_fields = self.convert_struct_fields(fields);
                    if !union_fields.is_empty() {
                        let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                        let mut layout = crate::common::types::StructLayout::for_union_with_packing(
                            &union_fields,
                            max_field_align,
                            *pragma_pack,
                            &*self.types.borrow_struct_layouts(),
                            reverse_sso.is_some_and(|v| v),
                        );
                        layout.apply_struct_aligned(*struct_aligned);
                        return layout.align;
                    }
                }
                struct_aligned.unwrap_or(1)
            }
            TypeSpecifier::Enum(name, variants, is_packed, underlying, _) => {
                let enum_type = CType::Enum(self.resolve_enum_type(
                    name,
                    variants,
                    *is_packed,
                    underlying.as_deref(),
                ));
                enum_type.align_ctx(&*self.types.borrow_struct_layouts())
            }
            TypeSpecifier::TypedefName(name) => {
                // A typedef-level `aligned(N)` replaces the alignment (may
                // lower it) — same rule as `FunctionLowering::alignof_type`.
                if let Some(&td_align) = self.types.typedef_alignments.get(name) {
                    td_align
                } else if let Some(ctype) = self.types.typedefs.get(name) {
                    ctype.align_ctx(&*self.types.borrow_struct_layouts())
                } else {
                    crate::common::types::target_ptr_size()
                }
            }
            TypeSpecifier::TypeofType(inner, _) => self.alignof_type_spec(inner),
            TypeSpecifier::Typeof(expr, _) => {
                if let Some(ctype) = self.infer_expr_ctype(expr) {
                    ctype.align_ctx(&*self.types.borrow_struct_layouts())
                } else {
                    crate::common::types::target_ptr_size() // fallback
                }
            }
            // GCC TYPE_ALIGN of a vector (full size on x86); the C11
            // _Alignof cap lives in `c11_alignof_type_spec`.
            TypeSpecifier::Vector(_, total_bytes) => {
                crate::common::types::vector_type_align(*total_bytes)
            }
            TypeSpecifier::ExtVector(inner, lanes) => {
                let element = self.ctype_from_type_spec(inner);
                ExtVectorLayout::new(&element, *lanes)
                    .map_or(crate::common::types::target_ptr_size(), |layout| {
                        layout.alignment
                    })
            }
            _ => crate::common::types::target_ptr_size(),
        }
    }

    /// Compute preferred (natural) alignment for a type specifier.
    /// Used by GCC's __alignof/__alignof__ which returns preferred alignment.
    /// On i686: __alignof__(long long) == 8, __alignof__(double) == 8.
    fn preferred_alignof_type_spec(&self, spec: &TypeSpecifier) -> usize {
        use crate::common::types::target_ptr_size;
        let ptr_sz = target_ptr_size();
        if ptr_sz != 4 {
            return self.alignof_type_spec(spec);
        }
        // On i686: long long and double have preferred alignment of 8
        match spec {
            TypeSpecifier::LongLong | TypeSpecifier::UnsignedLongLong => 8,
            TypeSpecifier::Double => 8,
            TypeSpecifier::ComplexDouble => 8,
            TypeSpecifier::Array(elem, _) => self.preferred_alignof_type_spec(elem),
            TypeSpecifier::TypedefName(name) => {
                // Typedef `aligned(N)` replaces the alignment (may lower it).
                if let Some(&td_align) = self.types.typedef_alignments.get(name) {
                    td_align
                } else if let Some(ctype) = self.types.typedefs.get(name) {
                    ctype.preferred_align_ctx(&*self.types.borrow_struct_layouts())
                } else {
                    target_ptr_size()
                }
            }
            TypeSpecifier::TypeofType(inner, _) => self.preferred_alignof_type_spec(inner),
            // An 8-byte enum prefers 8 like `long long` (GCC `__alignof__`, -m32).
            TypeSpecifier::Enum(name, variants, is_packed, underlying, _) => CType::Enum(
                self.resolve_enum_type(name, variants, *is_packed, underlying.as_deref()),
            )
            .preferred_align_ctx(&*self.types.borrow_struct_layouts()),
            TypeSpecifier::Typeof(expr, _) => {
                if let Some(ctype) = self.infer_expr_ctype(expr) {
                    ctype.preferred_align_ctx(&*self.types.borrow_struct_layouts())
                } else {
                    target_ptr_size()
                }
            }
            TypeSpecifier::Vector(_, total_bytes) => {
                crate::common::types::vector_type_align(*total_bytes)
            }
            TypeSpecifier::ExtVector(inner, lanes) => {
                let element = self.ctype_from_type_spec(inner);
                ExtVectorLayout::new(&element, *lanes)
                    .map_or_else(|| self.alignof_type_spec(spec), |layout| layout.alignment)
            }
            _ => self.alignof_type_spec(spec),
        }
    }

    /// Convert struct field declarations to StructField for layout computation.
    fn convert_struct_fields(
        &self,
        fields: &[StructFieldDecl],
    ) -> Vec<crate::common::types::StructField> {
        fields
            .iter()
            .filter_map(|f| {
                let ty = self.ctype_from_type_spec_with_derived(&f.type_spec, &f.derived);
                let name = f.name.clone().unwrap_or_default();
                let bit_width = f
                    .bit_width
                    .as_ref()
                    .and_then(|bw| self.eval_const_expr(bw)?.to_i64().map(|v| v as u32));
                let typedef_alignment = |ts: &TypeSpecifier| match ts {
                    TypeSpecifier::TypedefName(td_name) => {
                        self.types.typedef_alignments.get(td_name).copied()
                    }
                    _ => None,
                };
                let alignas_type = f.alignas_type.as_ref().map(|ts| {
                    let natural = self
                        .ctype_from_type_spec(ts)
                        .align_ctx(&*self.types.borrow_struct_layouts());
                    natural.max(typedef_alignment(ts).unwrap_or(0))
                });
                let field_alignment =
                    crate::common::types::strictest_alignment([f.alignment, alignas_type]);
                // A typedef-level `aligned` REPLACES the type's alignment
                // (it may lower it); see `StructField::type_align`.
                let type_align = typedef_alignment(&f.type_spec);
                // C11 6.7.2.1p13: unnamed non-aggregate members are constraint
                // violations GCC ignores entirely; drop from layout + init.
                if f.name.is_none()
                    && bit_width.is_none()
                    && !matches!(
                        ty,
                        crate::common::types::CType::Struct(_)
                            | crate::common::types::CType::Union(_)
                    )
                {
                    return None;
                }
                Some(crate::common::types::StructField {
                    use_attrs: f.use_attrs.clone(),
                    declaration_span: f.span,
                    own_cvr: None,
                    written_typedef: crate::common::qualifiers::written_typedef(&f.type_spec),
                    name,
                    ty,
                    bit_width,
                    alignment: field_alignment,
                    type_align,
                    is_packed: f.is_packed,
                    base_volatile: f.base_volatile,
                    base_const: crate::common::qualifiers::type_name_const_base(
                        &f.type_spec,
                        f.base_const,
                        &self.type_checker(),
                    ),
                    object_volatile: f.object_volatile,
                    object_const: f.object_const,
                    counted_by: f.counted_by.clone(),
                    pointer_quals: Vec::new(),
                })
            })
            .collect()
    }

    /// Check if an expression is always non-zero at compile time, even if we
    /// can't compute its exact numeric value. String literals are always
    /// non-null pointers, so `"hello" || 0` should evaluate to 1 in static
    /// initializers.
    fn expr_is_always_nonzero(expr: &Expr) -> bool {
        match expr {
            Expr::StringLiteral(..)
            | Expr::WideStringLiteral(..)
            | Expr::Char16StringLiteral(..) => true,
            Expr::Cast(_, inner, _, _) => Self::expr_is_always_nonzero(inner),
            _ => false,
        }
    }

    /// Convert a TypeSpecifier to CType using the TypeContext for typedef/struct resolution.
    /// Convert a TypeSpecifier to CType via `ExprTypeChecker::resolve_type_spec`
    /// so constant evaluation (`_Static_assert`, enum/bitfield bounds, array sizes,
    /// `__builtin_types_compatible_p`) never diverges from expression type checking
    /// or IR lowering on function-pointer parameters, constant array bounds,
    /// nested `typeof(expr)`, address spaces, or inline record definitions.
    fn ctype_from_type_spec(&self, spec: &TypeSpecifier) -> CType {
        self.type_checker().resolve_type_spec(spec)
    }

    /// Convert a TypeSpecifier with derived declarators to CType via the shared
    /// `type_builder` implementation.
    fn ctype_from_type_spec_with_derived(
        &self,
        spec: &TypeSpecifier,
        derived: &[DerivedDeclarator],
    ) -> CType {
        let base = self.ctype_from_type_spec(spec);
        if derived.is_empty() {
            return base;
        }
        crate::common::type_builder::build_full_ctype_with_callbacks(
            base,
            derived,
            &|ts| self.ctype_from_type_spec(ts),
            &|e, _| self.eval_const_expr(e).and_then(|c| c.to_usize()),
        )
    }
}

/// The shadowing decision of [`SemaConstEval::fold_as_library_function`], split
/// out from the symbol table so it can be tested without building a sema
/// context.
///
/// `declared_function` is `None` when nothing visible declares the name,
/// `Some(true)` when the innermost visible declaration is a function, and
/// `Some(false)` when it is anything else (an object, a typedef, an enumerator).
/// `depth` is the scope depth of that declaration, 0 being file scope.
fn library_call_is_foldable(declared_function: Option<bool>, depth: Option<usize>) -> bool {
    match declared_function {
        // Nothing visible: an ordinary call to the library function.
        None => true,
        // A function declaration at file scope is a prototype for the library
        // function itself (or a definition of it, which the A13/A14 symbol
        // inventory handles separately). A block-scope one is either a redundant
        // prototype, where folding is harmless, or a GNU nested function
        // definition, where folding is wrong; distinguishing them needs a scan
        // of the mangled `parent.name` keys in `functions`, which is quadratic,
        // so both are declined -- the safe answer, and the one gcc 14.2 agrees
        // with on every measured cell of the shadowing matrix.
        Some(true) => depth.unwrap_or(0) == 0,
        // An object, typedef or enumerator of that name shadows the library
        // function (C11 6.2.1p4), at any depth.
        Some(false) => false,
    }
}

#[cfg(test)]
mod library_name_shadowing_tests {
    use super::library_call_is_foldable;

    #[test]
    fn nothing_visible_folds_as_the_library_function() {
        assert!(library_call_is_foldable(None, None));
    }

    #[test]
    fn a_file_scope_function_declaration_folds() {
        // The ordinary hosted shape: <string.h> declares `size_t strlen(const
        // char *)` at file scope, and the call is to the library function.
        assert!(library_call_is_foldable(Some(true), Some(0)));
    }

    #[test]
    fn a_block_scope_function_declaration_declines() {
        // Redundant prototype or GNU nested definition: declined, both.
        assert!(!library_call_is_foldable(Some(true), Some(1)));
        assert!(!library_call_is_foldable(Some(true), Some(3)));
    }

    #[test]
    fn an_unknown_depth_is_treated_as_file_scope() {
        // `lookup_depth` answers `None` when the symbol table has no scope for
        // the name (global constant evaluation before any scope is pushed);
        // treating that as file scope keeps static initializers foldable.
        assert!(library_call_is_foldable(Some(true), None));
    }

    #[test]
    fn a_non_function_declaration_declines_at_every_depth() {
        // A pointer object, a plain object, a typedef or an enumerator named
        // after a library function shadows it wherever it is declared.
        assert!(!library_call_is_foldable(Some(false), Some(0)));
        assert!(!library_call_is_foldable(Some(false), Some(1)));
        assert!(!library_call_is_foldable(Some(false), None));
    }

    #[test]
    fn the_decision_space_is_exhaustively_pinned() {
        // Every input the seam can receive, so a future edit cannot flip one
        // case without flipping a pinned answer.
        let table = [
            ((None, None), true),
            ((Some(true), None), true),
            ((Some(true), Some(0)), true),
            ((Some(true), Some(1)), false),
            ((Some(true), Some(2)), false),
            ((Some(false), None), false),
            ((Some(false), Some(0)), false),
            ((Some(false), Some(1)), false),
        ];
        for ((declared, depth), want) in table {
            assert_eq!(
                library_call_is_foldable(declared, depth),
                want,
                "declared={declared:?} depth={depth:?}"
            );
        }
    }
}
