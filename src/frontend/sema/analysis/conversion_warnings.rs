//! Bounded front-end conversion diagnostics, independently controllable through
//! the shared warning registry. The policy follows GCC 16.2's distinction among
//! overflow, sign changes, ordinary narrowing, and real-number conversions.
//! It is deliberately not optimizer value-range analysis, complex/decimal
//! conversion analysis, or -Warith-conversion.
use super::{SemanticAnalyzer, gcc_format_type_name};
use crate::common::error::WarningKind;
use crate::common::source::Span;
use crate::common::types::{CType, PtrQuals};
use crate::frontend::parser::ast::{BinOp, Expr, UnaryOp};
use crate::frontend::sema::const_eval::{ConstantProofMode, SemaConstEval};

#[derive(Clone, Copy, Debug)]
pub(super) enum Integer {
    Signed(i128),
    Unsigned(u128),
}

impl Integer {
    fn bits(self) -> u128 {
        match self {
            Self::Signed(n) => n as u128,
            Self::Unsigned(n) => n,
        }
    }
    fn fits(self, bits: u32, signed: bool) -> bool {
        let max = if signed {
            (1u128 << (bits - 1)) - 1
        } else if bits == 128 {
            u128::MAX
        } else {
            (1u128 << bits) - 1
        };
        match self {
            Self::Unsigned(n) => n <= max,
            Self::Signed(n) if n >= 0 => n as u128 <= max,
            Self::Signed(n) => signed && (bits == 128 || n >= -(1i128 << (bits - 1))),
        }
    }
    pub(super) fn converted(self, bits: u32, signed: bool) -> Self {
        let low = self.bits()
            & if bits == 128 {
                u128::MAX
            } else {
                (1u128 << bits) - 1
            };
        if !signed {
            return Self::Unsigned(low);
        }
        Self::Signed(if bits == 128 {
            low as i128
        } else if low & (1 << (bits - 1)) != 0 {
            (low | (u128::MAX << bits)) as i128
        } else {
            low as i128
        })
    }
    fn magnitude(self) -> u128 {
        match self {
            Self::Signed(n) => n.unsigned_abs(),
            Self::Unsigned(n) => n,
        }
    }
    fn as_f64(self) -> f64 {
        match self {
            Self::Signed(n) => n as f64,
            Self::Unsigned(n) => n as f64,
        }
    }
    pub(super) fn text(self) -> String {
        match self {
            Self::Signed(n) if n < i128::from(i64::MIN) => format!("-0x{:x}", n.unsigned_abs()),
            Self::Signed(n) if n > i128::from(u64::MAX) => format!("0x{n:x}"),
            Self::Unsigned(n) if n > u128::from(u64::MAX) => format!("0x{n:x}"),
            Self::Signed(n) => n.to_string(),
            Self::Unsigned(n) => n.to_string(),
        }
    }
}

fn integer_shape(ty: &CType) -> Option<(u32, bool)> {
    match ty {
        CType::Enum(e) => integer_shape(&e.compatible_ctype()),
        CType::Bool => Some((1, false)),
        t if t.is_integer() => Some(((t.size() * 8) as u32, t.is_signed())),
        _ => None,
    }
}

fn real_precision(ty: &CType) -> Option<u32> {
    match ty {
        CType::Float => Some(24),
        CType::Double => Some(53),
        CType::LongDouble => Some(if crate::common::types::target_long_double_is_f128() {
            113
        } else {
            64
        }),
        CType::Float128 => Some(113),
        CType::Float16 => Some(11),
        CType::BFloat16 => Some(8),
        _ => None,
    }
}

/// GCC's decimal scientific spelling for the ordinary real constants this
/// module can represent exactly. Extended formats are never rounded via f64
/// just to manufacture a diagnostic value.
fn real_text(value: f64, ty: &CType) -> String {
    let suffix = if matches!(ty, CType::Float) { "f" } else { "" };
    if value.is_infinite() {
        return format!(
            "{}Inf{suffix}",
            if value.is_sign_negative() { "-" } else { "+" }
        );
    }
    // GCC prints enough digits to recover the binary value (9/17), then
    // removes trailing zeroes but keeps a decimal point and one digit.
    let s = if matches!(ty, CType::Float) {
        format!("{value:.8e}")
    } else {
        format!("{value:.16e}")
    };
    let Some((mantissa, exponent)) = s.split_once('e') else {
        return s;
    };
    let mantissa = mantissa.trim_end_matches('0');
    let dot = if mantissa.ends_with('.') { "0" } else { "" };
    let sign = if exponent.starts_with('-') { "" } else { "+" };
    format!("{mantissa}{dot}e{sign}{exponent}{suffix}")
}

fn arithmetic_type_name(ty: &CType) -> String {
    if matches!(ty, CType::UInt128) {
        "__int128 unsigned".to_owned()
    } else {
        gcc_format_type_name(ty)
    }
}

impl SemanticAnalyzer {
    /// Traditional bit builtins have fixed unsigned prototypes, unlike their
    /// type-generic `g` forms. Their implicit argument conversions still warn
    /// inside an unevaluated constant query, exactly as an explicit call does.
    pub(super) fn check_fixed_bit_builtin_call(
        &self,
        name: &str,
        args: &[Expr],
        span: Span,
    ) -> bool {
        let parameter = match name {
            "__builtin_clz" | "__builtin_ctz" | "__builtin_popcount" | "__builtin_parity" => {
                CType::UInt
            }
            "__builtin_clzl" | "__builtin_ctzl" | "__builtin_popcountl" | "__builtin_parityl" => {
                CType::ULong
            }
            "__builtin_clzll"
            | "__builtin_ctzll"
            | "__builtin_popcountll"
            | "__builtin_parityll" => CType::ULongLong,
            _ => return false,
        };
        self.check_call_arguments(name, args, &[(parameter, None)], false, span);
        true
    }

    pub(super) fn diagnostic_constant(&self, expr: &Expr) -> Option<crate::ir::reexports::IrConst> {
        self.diagnostic_constant_mode(expr, false)
    }

    pub(super) fn source_diagnostic_constant(
        &self,
        expr: &Expr,
    ) -> Option<crate::ir::reexports::IrConst> {
        self.diagnostic_constant_mode(expr, true)
    }

    fn diagnostic_constant_mode(
        &self,
        expr: &Expr,
        preserve_operators: bool,
    ) -> Option<crate::ir::reexports::IrConst> {
        SemaConstEval {
            const_values: None,
            not_const: None,
            proof_mode: ConstantProofMode::Diagnostic {
                preserve_operators,
                fold_query_objects: self.optimize_builtin_constants
                    && self.current_return_type.is_some(),
            },
            named_constants_only: !self.diagnostic_static_initializer.get(),
            // GCC resolves constant queries immediately at O0, but leaves
            // unproven queries visible to source diagnostics when optimizing.
            folding_initializer: !self.optimize_builtin_constants
                || self.diagnostic_static_initializer.get(),
            ..self.sema_const_eval()
        }
        .eval_const_expr(expr)
    }

    pub(super) fn diagnostic_integer(&self, expr: &Expr, ty: &CType) -> Option<Integer> {
        let (bits, signed) = integer_shape(ty)?;
        let value = self.diagnostic_constant(expr)?.to_i128()?;
        Some(Integer::Signed(value).converted(bits, signed))
    }

    /// With constant arms but a runtime condition, the conversion has no
    /// single result constant. GCC names the first unsafe arm, not a fabricated
    /// converted value; it still distinguishes a sign change from narrowing.
    fn conditional_constant(
        &self,
        expr: &Expr,
        to: &CType,
    ) -> Option<(Integer, CType, WarningKind)> {
        let (a, b) = match expr {
            Expr::Conditional(_, a, b, _) | Expr::GnuConditional(a, b, _) => (a, b),
            _ => return None,
        };
        let (bits, signed) = integer_shape(to)?;
        let checker = self.expr_type_checker();
        let a_type = checker.infer_expr_ctype(a)?;
        let b_type = checker.infer_expr_ctype(b)?;
        let a_value = self.diagnostic_integer(a, &a_type)?;
        let b_value = self.diagnostic_integer(b, &b_type)?;
        for (value, ty) in [(a_value, a_type), (b_value, b_type)] {
            if !value.fits(bits, signed) {
                let kind = if value.fits(bits, !signed) && ty.is_signed() != signed {
                    WarningKind::SignConversion
                } else {
                    WarningKind::Conversion
                };
                return Some((value, ty, kind));
            }
        }
        None
    }

    /// The nonconstant classification, including GCC's safe widening-cast,
    /// boolean and bit-mask controls. No expression is reevaluated for effects.
    fn arithmetic_conversion_kind(
        &self,
        expr: &Expr,
        from: &CType,
        to: &CType,
    ) -> Option<WarningKind> {
        if from == to || matches!(to, CType::Bool) {
            return None;
        }
        if let Some((_, _, kind)) = self.conditional_constant(expr, to) {
            return Some(kind);
        }
        if let Expr::Conditional(_, a, b, _) | Expr::GnuConditional(a, b, _) = expr {
            let kind = |e: &Expr| {
                let source = self.expr_type_checker().infer_expr_ctype(e)?;
                if let (Some((bits, signed)), Some(value)) =
                    (integer_shape(to), self.diagnostic_integer(e, &source))
                {
                    if value.fits(bits, signed) {
                        return None;
                    }
                }
                self.arithmetic_conversion_kind(e, &source, to)
            };
            return kind(a).or_else(|| kind(b));
        }
        if let (Some((fb, fs)), Some((tb, ts))) = (integer_shape(from), integer_shape(to)) {
            if Self::is_boolean_result_expr(expr, from) {
                return None;
            }
            if let Expr::Cast(_, inner, ..) = expr
                && let Some(inner_ty) = self.expr_type_checker().infer_expr_ctype(inner)
                && let Some((ib, is)) = integer_shape(&inner_ty)
                && ((ib <= fb && is == fs) || (ib < fb && !is && fs))
            {
                return self.arithmetic_conversion_kind(inner, &inner_ty, to);
            }
            if let Expr::BinaryOp(BinOp::BitAnd, a, b, _) = expr {
                for operand in [a, b] {
                    if let Some(ty) = self.expr_type_checker().infer_expr_ctype(operand)
                        && let Some(value) = self.diagnostic_integer(operand, &ty)
                        && ((value.fits(tb, true) && value.fits(tb, false))
                            || (!ty.is_signed() && value.fits(tb, ts)))
                    {
                        return None;
                    }
                }
            }
            let kind = if tb < fb {
                WarningKind::Conversion
            } else if (tb == fb && fs != ts) || (!ts && fs) {
                WarningKind::SignConversion
            } else {
                return None;
            };
            // GCC reserves narrowing arithmetic whose OPERANDS fit for the
            // separate -Warith-conversion leaf (not claimed here).
            let operands: Option<(&Expr, Option<&Expr>)> = match expr {
                Expr::BinaryOp(op, a, b, _) | Expr::CompoundAssign(op, a, b, _)
                    if matches!(
                        op,
                        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
                    ) =>
                {
                    Some((a, Some(b)))
                }
                Expr::BinaryOp(BinOp::Shl | BinOp::Shr, a, _, _) => Some((a, None)),
                Expr::UnaryOp(
                    UnaryOp::Neg | UnaryOp::BitNot | UnaryOp::PreInc | UnaryOp::PreDec,
                    a,
                    _,
                )
                | Expr::PostfixOp(_, a, _) => Some((a, None)),
                _ => None,
            };
            if let Some((a, b)) = operands {
                let safe = |e: &Expr| {
                    self.expr_type_checker()
                        .infer_expr_ctype(e)
                        .is_some_and(|t| {
                            if let Some(value) = self.diagnostic_integer(e, &t) {
                                value.fits(tb, ts)
                            } else {
                                self.arithmetic_conversion_kind(e, &t, to).is_none()
                            }
                        })
                };
                if safe(a) && b.is_none_or(safe) {
                    return None;
                }
            }
            return Some(kind);
        }
        if let (Some((bits, signed)), Some(precision)) = (integer_shape(from), real_precision(to)) {
            return (bits - u32::from(signed) > precision).then_some(WarningKind::Conversion);
        }
        if real_precision(from).is_some() && integer_shape(to).is_some() {
            return Some(WarningKind::FloatConversion);
        }
        if let (Some(a), Some(b)) = (real_precision(from), real_precision(to)) {
            return (a > b).then_some(WarningKind::FloatConversion);
        }
        None
    }

    pub(super) fn warn_implicit_arithmetic(
        &self,
        expr: &Expr,
        from: &CType,
        to: &CType,
        span: Span,
    ) {
        if self.unevaluated_depth.get() != 0
            || self.div_zero_quiet.get() != 0
            || from == to
            || matches!(to, CType::Bool)
            || (integer_shape(from).is_none() && real_precision(from).is_none())
            || (integer_shape(to).is_none() && real_precision(to).is_none())
        {
            return;
        }
        let enabled = {
            let diagnostics = self.diagnostics.borrow();
            [
                WarningKind::Overflow,
                WarningKind::Conversion,
                WarningKind::SignConversion,
                WarningKind::FloatConversion,
            ]
            .iter()
            .any(|&kind| diagnostics.warning_enabled_at(kind, span))
        };
        if !enabled {
            return;
        }
        let from_text = arithmetic_type_name(from);
        let to_text = arithmetic_type_name(to);
        let mut constant_message = None;
        let kind;
        if let Some(value) = self.diagnostic_integer(expr, from) {
            if let Some((bits, signed)) = integer_shape(to) {
                if value.fits(bits, signed) {
                    return;
                }
                let converted = value.converted(bits, signed);
                let overflow = !value.fits(bits, !signed);
                kind = if overflow {
                    WarningKind::Overflow
                } else if from.is_signed() != signed {
                    WarningKind::SignConversion
                } else {
                    WarningKind::Conversion
                };
                let prefix = if overflow && signed {
                    "overflow in "
                } else if !signed && from.is_signed() {
                    "unsigned "
                } else if signed && !from.is_signed() && kind == WarningKind::SignConversion {
                    "signed "
                } else {
                    ""
                };
                constant_message = Some(format!(
                    "{prefix}conversion from '{from_text}' to '{to_text}' changes value from '{}' to '{}'",
                    value.text(),
                    converted.text()
                ));
            } else if let Some(precision) = real_precision(to) {
                let magnitude = value.magnitude();
                let significant = if magnitude == 0 {
                    0
                } else {
                    128 - magnitude.leading_zeros() - magnitude.trailing_zeros()
                };
                if significant <= precision {
                    return;
                }
                kind = WarningKind::FloatConversion;
                if matches!(to, CType::Float | CType::Double) {
                    let converted = if matches!(to, CType::Float) {
                        value.as_f64() as f32 as f64
                    } else {
                        value.as_f64()
                    };
                    constant_message = Some(format!(
                        "conversion from '{from_text}' to '{to_text}' changes value from '{}' to '{}'",
                        value.text(),
                        real_text(converted, to)
                    ));
                }
            } else {
                return;
            }
        } else if matches!(from, CType::Float | CType::Double)
            && let Some(value) = self.diagnostic_constant(expr).and_then(|v| v.to_f64())
        {
            if let Some((bits, signed)) = integer_shape(to) {
                if !value.is_finite() {
                    return;
                }
                let min = if signed {
                    -(2f64).powi((bits - 1) as i32)
                } else {
                    0.0
                };
                let max_exclusive = (2f64).powi((bits - u32::from(signed)) as i32);
                let overflow = value.trunc() < min || value.trunc() >= max_exclusive;
                if overflow && !self.diagnostic_static_initializer.get() {
                    if value.trunc() != value {
                        self.diagnostics.borrow_mut().warning_with_kind(
                            format!("conversion from '{from_text}' to '{to_text}' changes the value of '{}'", real_text(value, from)),
                            span, WarningKind::FloatConversion);
                    }
                    return;
                }
                if !overflow && value.trunc() == value {
                    return;
                }
                kind = if overflow {
                    WarningKind::Overflow
                } else {
                    WarningKind::FloatConversion
                };
                let converted = if signed {
                    let max = if bits == 128 {
                        i128::MAX
                    } else {
                        (1i128 << (bits - 1)) - 1
                    };
                    let min = if bits == 128 {
                        i128::MIN
                    } else {
                        -(1i128 << (bits - 1))
                    };
                    Integer::Signed((value as i128).clamp(min, max))
                } else {
                    let max = if bits == 128 {
                        u128::MAX
                    } else {
                        (1u128 << bits) - 1
                    };
                    Integer::Unsigned((value as u128).min(max))
                };
                let prefix = if overflow { "overflow in " } else { "" };
                constant_message = Some(format!(
                    "{prefix}conversion from '{from_text}' to '{to_text}' changes value from '{}' to '{}'",
                    real_text(value, from),
                    converted.text()
                ));
            } else if matches!(to, CType::Float) {
                let converted = value as f32 as f64;
                if converted == value || value.is_nan() {
                    return;
                }
                kind = WarningKind::FloatConversion;
                constant_message = Some(format!(
                    "conversion from '{from_text}' to '{to_text}' changes value from '{}' to '{}'",
                    real_text(value, from),
                    real_text(converted, to)
                ));
            } else {
                return;
            }
        } else {
            let Some(k) = self.arithmetic_conversion_kind(expr, from, to) else {
                return;
            };
            kind = k;
            if let Some((value, ty, _)) = self.conditional_constant(expr, to) {
                let prefix = if kind == WarningKind::SignConversion {
                    if to.is_signed() {
                        "signed "
                    } else {
                        "unsigned "
                    }
                } else {
                    ""
                };
                constant_message = Some(format!(
                    "{prefix}conversion from '{}' to '{to_text}' changes the value of '{}'",
                    arithmetic_type_name(&ty),
                    value.text()
                ));
            }
        }
        // Default-on overflow is syntactic, even in dead statements. Suppress
        // conditional operands that cannot be evaluated just as division-by-zero
        // does, but not the unrelated declaration-use diagnostics.
        if self.unevaluated_depth.get() != 0 || self.div_zero_quiet.get() != 0 {
            return;
        }
        let message = constant_message.unwrap_or_else(|| {
            if kind == WarningKind::SignConversion {
                format!(
                    "conversion to '{to_text}' from '{from_text}' may change the sign of the result"
                )
            } else {
                format!("conversion from '{from_text}' to '{to_text}' may change value")
            }
        });
        self.diagnostics
            .borrow_mut()
            .warning_with_kind(message, span, kind);
    }

    pub(super) fn discarded_identity_operand<'a>(
        &self,
        op: BinOp,
        lhs: &'a Expr,
        rhs: &'a Expr,
    ) -> Option<&'a Expr> {
        let int = |expr: &Expr| self.diagnostic_constant(expr).and_then(|v| v.to_i128());
        match (op, int(lhs), int(rhs)) {
            (BinOp::Add | BinOp::BitOr | BinOp::BitXor, Some(0), _) => Some(rhs),
            (BinOp::Add | BinOp::Sub | BinOp::BitOr | BinOp::BitXor, _, Some(0)) => Some(lhs),
            (BinOp::Mul, Some(1), _) => Some(rhs),
            (BinOp::Mul | BinOp::Div, _, Some(1)) => Some(lhs),
            _ => None,
        }
    }

    pub(super) fn warn_conditional_conversions(&self, a: &Expr, b: &Expr, span: Span) {
        self.warn_binary_conversions(BinOp::Add, a, b, span);
    }

    pub(super) fn warn_compound_conversion(
        &self,
        expr: &Expr,
        op: BinOp,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) {
        self.warn_binary_conversions(op, lhs, rhs, span);
        let checker = self.expr_type_checker();
        if let (Some(l), Some(r)) = (checker.infer_expr_ctype(lhs), checker.infer_expr_ctype(rhs)) {
            if !(l.is_integer() || real_precision(&l).is_some())
                || !(r.is_integer() || real_precision(&r).is_some())
            {
                return;
            }
            let common = if matches!(op, BinOp::Shl | BinOp::Shr) {
                l.integer_promoted()
            } else {
                CType::usual_arithmetic_conversion(&l, &r)
            };
            self.warn_implicit_arithmetic(expr, &common, &l, span);
        }
    }

    pub(super) fn warn_binary_conversions(&self, op: BinOp, lhs: &Expr, rhs: &Expr, span: Span) {
        if op.is_comparison()
            || matches!(
                op,
                BinOp::LogicalAnd | BinOp::LogicalOr | BinOp::Shl | BinOp::Shr
            )
        {
            return;
        }
        let checker = self.expr_type_checker();
        let (Some(l), Some(r)) = (checker.infer_expr_ctype(lhs), checker.infer_expr_ctype(rhs))
        else {
            return;
        };
        if !(l.is_integer() || real_precision(&l).is_some())
            || !(r.is_integer() || real_precision(&r).is_some())
        {
            return;
        }
        let common = CType::usual_arithmetic_conversion(&l, &r);
        self.warn_implicit_arithmetic(lhs, &l, &common, span);
        self.warn_implicit_arithmetic(rhs, &r, &common, span);
    }

    pub(super) fn warn_cast_qualifiers(&self, expr: &Expr, inner: &Expr, span: Span) {
        if !self
            .diagnostics
            .borrow()
            .warning_enabled_at(WarningKind::CastQual, span)
        {
            return;
        }
        let checker = self.expr_type_checker();
        let (Some(from), Some(to)) = (
            checker.infer_value_ctype(inner),
            checker.infer_expr_ctype(expr),
        ) else {
            return;
        };
        let (mut f, mut t) = (&from, &to);
        let mut discarded = 0;
        let mut added_without_const = false;
        let mut const_between = true;
        let mut depth = 0;
        while let (CType::Pointer(fi, fq), CType::Pointer(ti, tq)) = (f, t) {
            if let (Some(a), Some(b)) = (fq.cvr(), tq.cvr()) {
                discarded |= a & !b;
                if depth > 0 && b & !a != 0 && !const_between {
                    added_without_const = true;
                }
                const_between &= b & PtrQuals::CONST != 0;
            } else {
                const_between = false;
            }
            f = fi;
            t = ti;
            depth += 1;
        }
        if discarded != 0 {
            self.diagnostics.borrow_mut().warning_with_kind(
                format!(
                    "cast discards '{}' qualifier from pointer target type",
                    crate::common::types::cvr_spelling(discarded)
                ),
                span,
                WarningKind::CastQual,
            );
        } else if added_without_const && f == t {
            self.diagnostics.borrow_mut().warning_with_kind(
                format!("to be safe all intermediate pointers in cast from '{}' to '{}' must be 'const' qualified", qualified_pointer_text(&from), qualified_pointer_text(&to)),
                span, WarningKind::CastQual);
        }
    }
}

fn qualified_pointer_text(ty: &CType) -> String {
    let mut layers = Vec::new();
    let mut leaf = ty;
    while let CType::Pointer(inner, quals) = leaf {
        layers.push(quals.cvr().unwrap_or(0));
        leaf = inner;
    }
    let mut text = gcc_format_type_name(leaf);
    for (i, &q) in layers.iter().rev().enumerate() {
        let quals = crate::common::types::cvr_spelling(q);
        if i == 0 && !quals.is_empty() {
            text = format!("{quals} {text}");
        } else if !quals.is_empty() {
            text.push_str(&format!(" {quals}"));
        }
        if i == 0 || !quals.is_empty() {
            text.push(' ');
        }
        text.push('*');
    }
    text
}
