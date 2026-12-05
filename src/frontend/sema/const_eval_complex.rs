//! Real projections for GNU alloca's implicitly converted immediate arguments.
//!
//! A complex value is not an `IrConst`: returning its real part from the
//! ordinary evaluator would corrupt truth tests, casts and constant queries.
//! Keep this conversion-specific proof separate, round in the component's
//! actual format, and never erase an observable imaginary computation.

use super::{
    BinOp, CType, Expr, ExprId, FxHashMap, IrConst, PtrQuals, RefCell, SemaConstEval, UnaryOp,
    shared_const_eval,
};

struct Projection<'a, 'sema> {
    evaluator: &'a SemaConstEval<'sema>,
    // A normal immediate parameter still evaluates its comma-left effects.
    // Alloca metadata does not use this value-only projection mode.
    parameter_effects: bool,
    // Cache both answers and refusals: a left-deep chain of complex products
    // otherwise recomputes both components exponentially at every level.
    components: RefCell<FxHashMap<(ExprId, bool), Option<IrConst>>>,
}

fn converted(value: IrConst, from: &CType, to: &CType) -> Option<IrConst> {
    if from == to {
        return Some(value);
    }
    shared_const_eval::f128_to_ctype(&shared_const_eval::f128_bytes_of(&value, Some(from))?, to)
}

fn zero(ty: &CType) -> Option<IrConst> {
    shared_const_eval::f128_to_ctype(&[0; 16], ty)
}

fn arithmetic(op: &BinOp, lhs: IrConst, rhs: IrConst, ty: &CType) -> Option<IrConst> {
    shared_const_eval::eval_binop_with_types(op, &lhs, &rhs, ty.size(), false, ty.size(), false)
}

fn finite(value: IrConst, ty: &CType) -> bool {
    shared_const_eval::f128_bytes_of(&value, Some(ty))
        .is_some_and(|bytes| (u128::from_le_bytes(bytes) >> 112) & 0x7fff != 0x7fff)
}

impl SemaConstEval<'_> {
    /// Object-size's second formal parameter is `int`, not size_t. Reuse
    /// the exact real projection but apply the actual parameter conversion.
    pub(crate) fn eval_int_parameter_constant(&self, expr: &Expr) -> Option<i32> {
        let projection = Projection {
            evaluator: self,
            parameter_effects: true,
            components: RefCell::new(FxHashMap::default()),
        };
        let (value, ty) = projection.alloca_scalar_constant(expr)?;
        if ty.is_integer() {
            let mut bits = value.to_i128()?;
            if ty.is_unsigned() && ty.size() < 16 {
                bits &= (1i128 << (ty.size() * 8)) - 1;
            }
            return Some(bits as i32);
        }
        let bytes = shared_const_eval::f128_bytes_of(&value, Some(&ty))?;
        // The general initializer converter deliberately saturates and maps
        // NaN to zero. Neither is a proof of a valid immediate parameter:
        // require a finite, representable truncated int instead.
        crate::common::long_double::f128_bytes_to_i128(&bytes)
            .and_then(|value| i32::try_from(value).ok())
    }

    /// C11 6.3.1.7 discards the imaginary component before the formal size_t
    /// conversion. This is not permission to discard that component's effects.
    pub(crate) fn eval_alloca_constant(&self, expr: &Expr) -> Option<u64> {
        let ty = self.const_ctype(expr)?;
        if !ty.is_complex()
            && let Some(value) = self.eval_const_expr(expr)
        {
            return crate::frontend::sema::alloca::size_constant(value, &ty);
        }
        let projection = Projection {
            evaluator: self,
            parameter_effects: false,
            components: RefCell::new(FxHashMap::default()),
        };
        let (value, ty) = projection.alloca_scalar_constant(expr)?;
        crate::frontend::sema::alloca::size_constant(value, &ty)
    }
}

impl Projection<'_, '_> {
    fn alloca_scalar_constant(&self, expr: &Expr) -> Option<(IrConst, CType)> {
        let ty = self.evaluator.const_ctype(expr)?;
        if self.parameter_effects
            && let Expr::Comma(_, right, _) = expr
        {
            return self.alloca_scalar_constant(right);
        }
        if self.parameter_effects
            && let Expr::BinaryOp(BinOp::BitAnd | BinOp::Mul, left, right, _) = expr
            && ty.is_integer()
            && [left, right].into_iter().any(|operand| {
                self.evaluator
                    .const_ctype(operand)
                    .is_some_and(|source| source.is_integer())
                    && self
                        .evaluator
                        .eval_const_expr(operand)
                        .is_some_and(|value| value.to_i128() == Some(0))
            })
        {
            // Only this value-only parameter proof may ignore an operand's
            // effects: lowering still evaluates the entire mode expression.
            // A floating multiply by zero is NOT such an identity.
            return Some((IrConst::I128(0), ty));
        }
        if ty.is_complex() {
            return Some((
                self.complex_component(expr, false)?,
                ty.complex_component_type(),
            ));
        }
        if let Some(value) = self.evaluator.eval_const_expr(expr) {
            return Some((value, ty));
        }
        let value = match expr {
            Expr::UnaryOp(op @ (UnaryOp::RealPart | UnaryOp::ImagPart), inner, _) => {
                self.complex_component(inner, *op == UnaryOp::ImagPart)?
            }
            Expr::Cast(_, inner, _, _) if self.evaluator.const_ctype(inner)?.is_complex() => {
                let component = self.evaluator.const_ctype(inner)?.complex_component_type();
                let real = self.complex_component(inner, false)?;
                if ty == CType::Bool {
                    let imag = self.complex_component(inner, true)?;
                    IrConst::I8(i8::from(
                        shared_const_eval::const_truth(&real, Some(&component))
                            || shared_const_eval::const_truth(&imag, Some(&component)),
                    ))
                } else {
                    converted(real, &component, &ty)?
                }
            }
            // Reuse scalar promotion/cast rules rather than inventing a
            // second evaluator for arithmetic around an explicit projection.
            Expr::BinaryOp(_, lhs, rhs, _) => self.fold_projected_scalar(expr, &[lhs, rhs])?,
            Expr::UnaryOp(
                UnaryOp::Plus | UnaryOp::Neg | UnaryOp::BitNot | UnaryOp::LogicalNot,
                inner,
                _,
            )
            | Expr::Cast(_, inner, _, _) => self.fold_projected_scalar(expr, &[inner])?,
            _ => return None,
        };
        Some((value, ty))
    }

    fn fold_projected_scalar(&self, expr: &Expr, inputs: &[&Expr]) -> Option<IrConst> {
        let mut values = FxHashMap::default();
        for &input in inputs {
            // Never feed a projected component back as the VALUE of a
            // complex node. Only explicit scalar projections enter this map.
            if self.evaluator.const_ctype(input)?.is_complex() {
                return None;
            }
            values.insert(input.id(), self.alloca_scalar_constant(input)?.0);
        }
        SemaConstEval {
            builtin_policy: self.evaluator.builtin_policy.clone(),
            const_values: Some(&values),
            not_const: None,
            ..*self.evaluator
        }
        .eval_const_expr(expr)
    }

    fn component_as(&self, expr: &Expr, imag: bool, target: &CType) -> Option<IrConst> {
        let ty = self.evaluator.const_ctype(expr)?;
        let from = if ty.is_complex() {
            ty.complex_component_type()
        } else {
            ty
        };
        converted(self.complex_component(expr, imag)?, &from, target)
    }

    fn complex_component(&self, expr: &Expr, imag: bool) -> Option<IrConst> {
        let key = (expr.id(), imag);
        if let Some(value) = self.components.borrow().get(&key) {
            return *value;
        }
        let value = self.complex_component_uncached(expr, imag);
        self.components.borrow_mut().insert(key, value);
        value
    }

    fn complex_component_uncached(&self, expr: &Expr, imag: bool) -> Option<IrConst> {
        let ty = self.evaluator.const_ctype(expr)?;
        if !ty.is_complex() {
            let (value, ty) = self.alloca_scalar_constant(expr)?;
            return if imag { zero(&ty) } else { Some(value) };
        }
        let component = ty.complex_component_type();
        match expr {
            Expr::ImaginaryLiteral(value, _) => Some(IrConst::F64(if imag { *value } else { 0.0 })),
            Expr::ImaginaryLiteralF32(value, _) => {
                Some(IrConst::F32(if imag { *value as f32 } else { 0.0 }))
            }
            Expr::ImaginaryLiteralLongDouble(value, bytes, _) => Some(if imag {
                IrConst::long_double_with_bytes(*value, *bytes)
            } else {
                IrConst::long_double(0.0)
            }),
            Expr::Cast(_, inner, _, _) => self.component_as(inner, imag, &component),
            Expr::UnaryOp(op @ (UnaryOp::Plus | UnaryOp::Neg | UnaryOp::BitNot), inner, _) => {
                // GNU's negation fold requires the complete complex
                // constant; unlike conjugation it cannot erase an unknown
                // component merely because size_t later projects the real.
                if *op == UnaryOp::Neg {
                    self.complex_component(inner, !imag)?;
                }
                let value = self.component_as(inner, imag, &component)?;
                if *op == UnaryOp::Neg || (*op == UnaryOp::BitNot && imag) {
                    // Multiplication by -1 preserves signed zero; 0 - x does not.
                    arithmetic(
                        &BinOp::Mul,
                        value,
                        converted(IrConst::I32(-1), &CType::Int, &component)?,
                        &component,
                    )
                } else {
                    Some(value)
                }
            }
            Expr::BinaryOp(op @ (BinOp::Add | BinOp::Sub), lhs, rhs, _) => {
                // An arbitrary complex sum is constant only when both
                // operands are. GNU additionally folds addition of a complex
                // zero; do not generalize that to a mixed real/complex sum.
                let complex_zero_identity = *op == BinOp::Add
                    && self.evaluator.const_ctype(lhs)?.is_complex()
                    && self.evaluator.const_ctype(rhs)?.is_complex()
                    && (self.is_complex_zero(lhs) || self.is_complex_zero(rhs));
                if !complex_zero_identity {
                    self.complex_component(lhs, !imag)?;
                    self.complex_component(rhs, !imag)?;
                }
                arithmetic(
                    op,
                    self.component_as(lhs, imag, &component)?,
                    self.component_as(rhs, imag, &component)?,
                    &component,
                )
            }
            Expr::BinaryOp(op @ (BinOp::Mul | BinOp::Div), lhs, rhs, _) => {
                // GNU folds the whole complex operation before projecting.
                // A finite real result cannot hide an imaginary overflow or
                // underflow. Cache both the paired proof and paired refusal.
                let pair = self.complex_product(op, lhs, rhs, &component);
                for part in [false, true] {
                    self.components.borrow_mut().insert(
                        (expr.id(), part),
                        pair.map(|values| values[usize::from(part)]),
                    );
                }
                pair.map(|values| values[usize::from(imag)])
            }
            Expr::Conditional(cond, yes, no, _) => {
                let value = self.evaluator.eval_const_expr(cond)?;
                let live = if self.evaluator.const_truth(&value, cond) {
                    yes
                } else {
                    no
                };
                self.component_as(live, imag, &component)
            }
            Expr::GenericSelection(controlling, associations, _) => {
                let index = self
                    .evaluator
                    .type_checker()
                    .generic_selection_index(controlling, associations)?;
                self.component_as(&associations[index].expr, imag, &component)
            }
            Expr::FunctionCall(callee, args, _) => {
                self.complex_call_component(callee, args, imag, &component)
            }
            _ => None,
        }
    }

    fn is_complex_zero(&self, expr: &Expr) -> bool {
        let Some(ty) = self.evaluator.const_ctype(expr) else {
            return false;
        };
        let component = ty.complex_component_type();
        [false, true].into_iter().all(|imag| {
            self.complex_component(expr, imag)
                .is_some_and(|v| !shared_const_eval::const_truth(&v, Some(&component)))
        })
    }

    fn complex_product(
        &self,
        op: &BinOp,
        lhs: &Expr,
        rhs: &Expr,
        ty: &CType,
    ) -> Option<[IrConst; 2]> {
        let parts = |expr| {
            Some([
                shared_const_eval::f128_bytes_of(&self.component_as(expr, false, ty)?, Some(ty))?,
                shared_const_eval::f128_bytes_of(&self.component_as(expr, true, ty)?, Some(ty))?,
            ])
        };
        let format = match ty {
            CType::Float => (24, -126, 127),
            CType::Double => (53, -1022, 1023),
            CType::LongDouble => (
                if crate::common::types::target_long_double_is_f128() {
                    113
                } else {
                    64
                },
                -16382,
                16383,
            ),
            _ => return None,
        };
        let (left, right) = (parts(lhs)?, parts(rhs)?);
        let fold = |imag| {
            let result = crate::common::long_double::finite_complex_component(
                left,
                right,
                *op == BinOp::Div,
                imag,
                format,
            )?;
            shared_const_eval::f128_to_ctype(&result, ty).filter(|v| finite(*v, ty))
        };
        Some([fold(false)?, fold(true)?])
    }

    fn complex_call_component(
        &self,
        callee: &Expr,
        args: &[Expr],
        imag: bool,
        ty: &CType,
    ) -> Option<IrConst> {
        let Expr::Identifier(name, _) = callee else {
            return None;
        };
        // A local function or function-pointer object is not this intrinsic.
        if self.evaluator.symbols.lookup(name).is_some() {
            return None;
        }
        match (name.as_str(), args) {
            ("__builtin_complex", [real, imaginary]) => {
                let (selected, discarded) = if imag {
                    (imaginary, real)
                } else {
                    (real, imaginary)
                };
                if !self.discardable_complex_component(discarded) {
                    return None;
                }
                let (value, from) = self.alloca_scalar_constant(selected)?;
                converted(value, &from, ty)
            }
            ("__builtin_choose_expr", [cond, yes, no]) => {
                let value = self.evaluator.eval_required_constant(cond)?;
                self.component_as(if value.is_nonzero() { yes } else { no }, imag, ty)
            }
            _ => None,
        }
    }

    fn discardable_complex_component(&self, expr: &Expr) -> bool {
        if self.evaluator.eval_const_expr(expr).is_some() {
            return true;
        }
        match expr {
            Expr::Identifier(..) => self
                .evaluator
                .type_checker()
                .lvalue_object_cvr(expr)
                .is_some_and(|q| q & (PtrQuals::VOLATILE | PtrQuals::ATOMIC) == 0),
            Expr::Cast(_, inner, _, _)
            | Expr::UnaryOp(UnaryOp::Plus | UnaryOp::Neg | UnaryOp::BitNot, inner, _) => {
                self.discardable_complex_component(inner)
            }
            Expr::BinaryOp(
                BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Shl
                | BinOp::Shr,
                lhs,
                rhs,
                _,
            ) => self.discardable_complex_component(lhs) && self.discardable_complex_component(rhs),
            // Division can trap. A known nonzero divisor is the deliberately
            // narrow proof here; an arbitrary call/conditional is not one.
            Expr::BinaryOp(BinOp::Div | BinOp::Mod, lhs, rhs, _) => {
                self.discardable_complex_component(lhs)
                    && self
                        .evaluator
                        .eval_const_expr(rhs)
                        .is_some_and(|v| self.evaluator.const_truth(&v, rhs))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_conversions_round_before_later_arithmetic() {
        let rounded = converted(IrConst::F64(16777217.0), &CType::Double, &CType::Float).unwrap();
        assert_eq!(rounded, IrConst::F32(16777216.0));
        let promoted = converted(rounded, &CType::Float, &CType::Double).unwrap();
        assert_eq!(
            arithmetic(
                &BinOp::Sub,
                promoted,
                IrConst::F64(16776704.0),
                &CType::Double
            ),
            Some(IrConst::F64(512.0))
        );
    }

    #[test]
    fn component_negation_keeps_negative_zero_and_nonfinite_is_not_finite() {
        assert_eq!(
            arithmetic(
                &BinOp::Mul,
                IrConst::F64(0.0),
                IrConst::F64(-1.0),
                &CType::Double
            )
            .unwrap()
            .to_hash_key(),
            IrConst::F64(-0.0).to_hash_key()
        );
        assert!(finite(IrConst::F64(-0.0), &CType::Double));
        for value in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            assert!(!finite(IrConst::F64(value), &CType::Double));
        }
    }
}
