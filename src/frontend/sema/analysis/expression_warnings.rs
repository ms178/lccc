//! Source-level diagnostics run before folding erases the offending expression.
//! Nothing here rewrites a value, changes an ABI, or reasons from a basename.
//! GCC c-warn/c-typeck and Clang SemaChecking informed the independent rules;
//! the executed GCC 16.2 fixtures, not git-HEAD implementation details, are the
//! compatibility contract. Side effects and volatile accesses are never equated.
use super::conversion_warnings::Integer;
use super::integer_range::{IntegerComparison, Relation};
use super::{SemanticAnalyzer, gcc_format_type_name};
use crate::common::error::WarningKind as W;
use crate::common::source::Span;
use crate::common::types::CType;
use crate::frontend::parser::ast::{BinOp, Expr, UnaryOp};

/// Structural equality without source locations. Use only after the caller
/// establishes whether side effects are allowed (identical branches) or forbidden
/// (self comparison). An explicit worklist avoids a second recursive AST walk.
pub(super) fn same_expression(mut a: &Expr, mut b: &Expr) -> bool {
    // Most comparisons fail at the root or compare two leaves. Allocate a
    // worklist only when equal non-leaf shapes actually require one.
    let mut work = Vec::new();
    loop {
        match (a, b) {
            (Expr::Identifier(x, _), Expr::Identifier(y, _))
            | (Expr::StringLiteral(x, _), Expr::StringLiteral(y, _))
            | (Expr::WideStringLiteral(x, _), Expr::WideStringLiteral(y, _))
            | (Expr::Char16StringLiteral(x, _), Expr::Char16StringLiteral(y, _))
            | (Expr::LabelAddr(x, _), Expr::LabelAddr(y, _))
                if x == y => {}
            (Expr::IntLiteral(x, _), Expr::IntLiteral(y, _))
            | (Expr::LongLiteral(x, _), Expr::LongLiteral(y, _))
            | (Expr::LongLongLiteral(x, _), Expr::LongLongLiteral(y, _))
                if x == y => {}
            (Expr::UIntLiteral(x, _), Expr::UIntLiteral(y, _))
            | (Expr::ULongLiteral(x, _), Expr::ULongLiteral(y, _))
            | (Expr::ULongLongLiteral(x, _), Expr::ULongLongLiteral(y, _))
                if x == y => {}
            (Expr::CharLiteral(x, _), Expr::CharLiteral(y, _)) if x == y => {}
            (Expr::FloatLiteral(x, _), Expr::FloatLiteral(y, _))
            | (Expr::FloatLiteralF32(x, _), Expr::FloatLiteralF32(y, _))
                if x.to_bits() == y.to_bits() => {}
            (Expr::BinaryOp(x, a, b, _), Expr::BinaryOp(y, c, d, _))
            | (Expr::CompoundAssign(x, a, b, _), Expr::CompoundAssign(y, c, d, _))
                if x == y =>
            {
                work.extend([(a.as_ref(), c.as_ref()), (b.as_ref(), d.as_ref())]);
            }
            (Expr::Assign(a, b, _), Expr::Assign(c, d, _))
            | (Expr::Comma(a, b, _), Expr::Comma(c, d, _))
            | (Expr::ArraySubscript(a, b, _), Expr::ArraySubscript(c, d, _)) => {
                work.extend([(a.as_ref(), c.as_ref()), (b.as_ref(), d.as_ref())]);
            }
            (Expr::UnaryOp(x, a, _), Expr::UnaryOp(y, b, _)) if x == y => work.push((a, b)),
            (Expr::PostfixOp(x, a, _), Expr::PostfixOp(y, b, _)) if x == y => work.push((a, b)),
            (Expr::AddressOf(a, _), Expr::AddressOf(b, _))
            | (Expr::Deref(a, _), Expr::Deref(b, _)) => work.push((a, b)),
            (Expr::MemberAccess(a, x, _), Expr::MemberAccess(b, y, _))
            | (Expr::PointerMemberAccess(a, x, _), Expr::PointerMemberAccess(b, y, _))
                if x == y =>
            {
                work.push((a, b))
            }
            (Expr::FunctionCall(a, x, _), Expr::FunctionCall(b, y, _)) if x.len() == y.len() => {
                work.push((a, b));
                work.extend(x.iter().zip(y));
            }
            (Expr::Conditional(a, b, c, _), Expr::Conditional(d, e, f, _)) => {
                work.extend([
                    (a.as_ref(), d.as_ref()),
                    (b.as_ref(), e.as_ref()),
                    (c.as_ref(), f.as_ref()),
                ]);
            }
            _ => return false,
        }
        let Some(next) = work.pop() else { return true };
        (a, b) = next;
    }
}

/// Candidate bucket key only: collisions are always checked structurally.
/// Locations are excluded; operator/literal/member identities are included.
/// One worklist visit per node, independent of source nesting depth.
pub(super) fn expression_key(expr: &Expr) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = crate::common::fx_hash::FxHasher::default();
    let mut work = vec![expr];
    while let Some(e) = work.pop() {
        std::mem::discriminant(e).hash(&mut hash);
        match e {
            Expr::Identifier(s, _)
            | Expr::StringLiteral(s, _)
            | Expr::WideStringLiteral(s, _)
            | Expr::Char16StringLiteral(s, _)
            | Expr::LabelAddr(s, _) => s.hash(&mut hash),
            Expr::IntLiteral(n, _) | Expr::LongLiteral(n, _) | Expr::LongLongLiteral(n, _) => {
                n.hash(&mut hash)
            }
            Expr::UIntLiteral(n, _) | Expr::ULongLiteral(n, _) | Expr::ULongLongLiteral(n, _) => {
                n.hash(&mut hash)
            }
            Expr::FloatLiteral(n, _) | Expr::FloatLiteralF32(n, _) => n.to_bits().hash(&mut hash),
            Expr::CharLiteral(c, _) => c.hash(&mut hash),
            Expr::BinaryOp(op, ..) | Expr::CompoundAssign(op, ..) => (*op as u8).hash(&mut hash),
            Expr::UnaryOp(op, ..) => (*op as u8).hash(&mut hash),
            Expr::PostfixOp(op, ..) => (*op as u8).hash(&mut hash),
            Expr::MemberAccess(_, name, _) | Expr::PointerMemberAccess(_, name, _) => {
                name.hash(&mut hash)
            }
            _ => {}
        }
        e.for_each_child(&mut |child| work.push(child));
    }
    hash.finish()
}

fn comparison(op: BinOp, order: std::cmp::Ordering) -> bool {
    match op {
        BinOp::Eq => order.is_eq(),
        BinOp::Ne => order.is_ne(),
        BinOp::Lt => order.is_lt(),
        BinOp::Le => order.is_le(),
        BinOp::Gt => order.is_gt(),
        BinOp::Ge => order.is_ge(),
        _ => false,
    }
}

impl SemanticAnalyzer {
    /// Keep notes tied to a diagnostic that actually survived pragmas,
    /// system-header suppression, deduplication and -w.
    pub(super) fn report_source_warning(
        &self,
        kind: W,
        text: impl Into<String>,
        span: Span,
    ) -> bool {
        let mut d = self.diagnostics.borrow_mut();
        let before = d.error_count() + d.warning_count();
        d.warning_with_kind(text, span, kind);
        d.error_count() + d.warning_count() > before
    }

    pub(super) fn warning_on(&self, kind: W, span: Span) -> bool {
        self.diagnostics.borrow().warning_enabled_at(kind, span)
    }

    pub(super) fn expression_from_macro(&self, expr: &Expr) -> bool {
        self.diagnostics
            .borrow()
            .share_source_manager()
            .is_some_and(|sm| {
                let mut found = sm.get_macro_expansion_at(expr.span()).is_some();
                expr.for_each_child(&mut |child| {
                    found |= sm.get_macro_expansion_at(child.span()).is_some();
                });
                found
            })
    }

    fn integer_for_warning(&self, expr: &Expr) -> Option<i128> {
        self.source_diagnostic_constant(expr)?.to_i128()
    }

    fn boolean_for_warning(&self, expr: &Expr) -> bool {
        // GNU vector comparisons produce zero/all-ones masks, not scalar
        // zero/one values. Their AST operator alone is not a boolean proof.
        self.expr_type_checker()
            .infer_expr_ctype(expr)
            .is_some_and(|ty| {
                ty == CType::Bool
                    || (ty.is_integer()
                        && (matches!(expr, Expr::BinaryOp(op, ..) if op.is_comparison())
                            || matches!(expr, Expr::UnaryOp(UnaryOp::LogicalNot, ..))))
            })
    }

    pub(super) fn warn_expression_binary(&self, op: BinOp, a: &Expr, b: &Expr, span: Span) {
        self.warn_integer_arithmetic_overflow(op, a, b, span);
        match op {
            BinOp::Div => self.warn_sizeof_division(a, b, span),
            BinOp::Shl | BinOp::Shr => self.warn_shift(op, a, b, span),
            BinOp::Add | BinOp::Sub => {
                let both_pointers = op == BinOp::Sub
                    && [a, b].iter().all(|e| {
                        matches!(
                            self.expr_type_checker().infer_expr_ctype(e),
                            Some(CType::Pointer(..))
                        )
                    });
                if both_pointers && self.warning_on(W::PointerArith, span) {
                    if [a,b].iter().any(|e| matches!(self.expr_type_checker().infer_expr_ctype(e),Some(CType::Pointer(t,_)) if *t==CType::Void)) {
                        self.diagnostics.borrow_mut().warning_with_kind("pointer of type 'void *' used in subtraction",span,W::PointerArith);
                    } else {
                        self.warn_pointer_arithmetic(a,span);
                    }
                } else {
                    self.warn_pointer_arithmetic(a, span);
                    self.warn_pointer_arithmetic(b, span);
                }
            }
            BinOp::LogicalAnd | BinOp::LogicalOr => {
                self.warn_boolean_context(a);
                self.warn_boolean_context(b);
                if self.warning_on(W::LogicalOp, span)
                    && !self.expression_from_macro(a)
                    && !self.expression_from_macro(b)
                {
                    let word = if op == BinOp::LogicalAnd { "and" } else { "or" };
                    let message = if !matches!(a, Expr::BinaryOp(op, ..) if IntegerComparison::accepts(*op))
                        && !matches!(a, Expr::UnaryOp(UnaryOp::LogicalNot, ..))
                        && self
                            .integer_for_warning(b)
                            .is_some_and(|n| n != 0 && n != 1)
                        && self.integer_for_warning(a).is_none()
                        && self
                            .expr_type_checker()
                            .infer_expr_ctype(a)
                            .is_some_and(|t| t.is_integer())
                    {
                        Some(format!("logical '{word}' applied to non-boolean constant"))
                    } else if same_expression(a, b)
                        && !self.has_side_effects(a)
                        && !self.has_side_effects(b)
                        && self.integer_for_warning(a).is_none()
                        && self.integer_for_warning(b).is_none()
                    {
                        Some(format!("logical '{word}' of equal expressions"))
                    } else {
                        self.logical_range_message(op, a, b)
                    };
                    if let Some(message) = message {
                        self.diagnostics.borrow_mut().warning_with_kind(
                            message,
                            span,
                            W::LogicalOp,
                        );
                    }
                }
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                self.warn_comparison(op, a, b, span);
            }
            _ => {}
        }
    }

    fn warn_comparison(&self, op: BinOp, a: &Expr, b: &Expr, span: Span) {
        if matches!(op, BinOp::Eq | BinOp::Ne) {
            if self.null_for_contract(b) {
                self.warn_nonnull_comparison(a, span);
            }
            if self.null_for_contract(a) {
                self.warn_nonnull_comparison(b, span);
            }
        }

        if self.warning_on(W::ArrayCompare, span)
            && matches!(
                self.expr_type_checker().infer_expr_ctype(a),
                Some(CType::Array(..))
            )
            && matches!(
                self.expr_type_checker().infer_expr_ctype(b),
                Some(CType::Array(..))
            )
        {
            self.diagnostics.borrow_mut().warning_with_kind(
                "comparison between two arrays",
                span,
                W::ArrayCompare,
            );
        }
        if self.warning_on(W::FloatEqual, span)
            && matches!(op, BinOp::Eq | BinOp::Ne)
            && [a, b].iter().any(|e| {
                self.expr_type_checker()
                    .infer_expr_ctype(e)
                    .is_some_and(|t| t.is_floating())
            })
        {
            self.diagnostics.borrow_mut().warning_with_kind(
                "comparing floating-point with '==' or '!=' is unsafe",
                span,
                W::FloatEqual,
            );
        }
        if self.warning_on(W::BoolCompare, span) {
            for (value, boolean, reverse) in [(b, a, false), (a, b, true)] {
                if self.boolean_for_warning(boolean)
                    && let Some(ty) = self.expr_type_checker().infer_expr_ctype(value)
                    && let Some(n) = self.diagnostic_integer(value, &ty)
                {
                    // Zero and one survive every integer promotion/common
                    // type. The constant must retain its C signedness: the
                    // signed IrConst carrier represents ULLONG_MAX as -1.
                    let test = |v: bool| {
                        let order = match n {
                            Integer::Signed(n) => i128::from(v).cmp(&n),
                            Integer::Unsigned(n) => u128::from(v).cmp(&n),
                        };
                        comparison(op, if reverse { order.reverse() } else { order })
                    };
                    let zero = test(false);
                    if zero == test(true) {
                        let result = if zero { "true" } else { "false" };
                        self.diagnostics.borrow_mut().warning_with_kind(
                            format!("comparison of constant '{}' with boolean expression is always {result}", n.text()), span, W::BoolCompare);
                        break;
                    }
                }
            }
        }
        if self.warning_on(W::LogicalNotParentheses, span)
            && matches!(a, Expr::UnaryOp(UnaryOp::LogicalNot, ..))
            && !self
                .diagnostics
                .borrow()
                .is_parenthesized_warning_root(a.span())
            && !self.only_boolean_operands(b)
            && !(matches!(op, BinOp::Eq | BinOp::Ne) && self.integer_for_warning(b) == Some(0))
        {
            if self.report_source_warning(
                W::LogicalNotParentheses,
                "logical not is only applied to the left hand side of comparison",
                span,
            ) {
                self.diagnostics.borrow_mut().note(
                    "add parentheses around left hand side expression to silence this warning",
                    a.span(),
                );
            }
        }
        if self.warning_on(W::TautologicalCompare, span)
            && !self.expression_from_macro(a)
            && !self.expression_from_macro(b)
            && self.integer_for_warning(a).is_none()
            && self.integer_for_warning(b).is_none()
            && !matches!(a, Expr::Cast(..))
            && !matches!(b, Expr::Cast(..))
            && !self.has_side_effects(a)
            && !self.has_side_effects(b)
            && ![a, b].iter().any(|e| {
                self.expr_type_checker()
                    .infer_expr_ctype(e)
                    .is_some_and(|t| t.is_floating())
            })
            && same_expression(a, b)
        {
            let truth = matches!(op, BinOp::Eq | BinOp::Le | BinOp::Ge);
            self.diagnostics.borrow_mut().warning_with_kind(
                format!("self-comparison always evaluates to {truth}"),
                span,
                W::TautologicalCompare,
            );
        }
        if self.warning_on(W::Address, span) && matches!(op, BinOp::Eq | BinOp::Ne) {
            for (address, null) in [(a, b), (b, a)] {
                if self.expr_type_checker().is_null_pointer_constant(null)
                    && let Some(name) = self.nonnull_address_name(address)
                {
                    let truth = op == BinOp::Ne;
                    if self.report_source_warning(W::Address,
                        format!("the comparison will always evaluate as '{truth}' for the address of '{name}' will never be NULL"),span) {
                        self.note_address_declaration(name);
                    }
                    break;
                }
            }
        }
    }

    /// The wrapped carrier is not evidence that signed constant arithmetic
    /// was in range. GCC retains its overflow warning even with -fwrapv.
    fn warn_integer_arithmetic_overflow(&self, op: BinOp, a: &Expr, b: &Expr, span: Span) {
        if !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul)
            || !self.warning_on(W::Overflow, span)
            || self.unevaluated_depth.get() != 0
            || self.div_zero_quiet.get() != 0
        {
            return;
        }
        let checker = self.expr_type_checker();
        let (Some(at), Some(bt)) = (checker.infer_expr_ctype(a), checker.infer_expr_ctype(b))
        else {
            return;
        };
        let ty = CType::usual_arithmetic_conversion(&at, &bt);
        if !ty.is_integer() || !ty.is_signed() {
            return;
        }
        let bits = (ty.size() * 8) as u32;
        let (Some(av), Some(bv)) = (
            self.diagnostic_integer(a, &at),
            self.diagnostic_integer(b, &bt),
        ) else {
            return;
        };
        let (Integer::Signed(av), Integer::Signed(bv)) =
            (av.converted(bits, true), bv.converted(bits, true))
        else {
            return;
        };
        let (exact, wrapped) = match op {
            BinOp::Add => (av.checked_add(bv), av.wrapping_add(bv)),
            BinOp::Sub => (av.checked_sub(bv), av.wrapping_sub(bv)),
            BinOp::Mul => (av.checked_mul(bv), av.wrapping_mul(bv)),
            _ => return,
        };
        let in_range = exact.is_some_and(|v| {
            bits == 128 || (-(1i128 << (bits - 1))..(1i128 << (bits - 1))).contains(&v)
        });
        if !in_range {
            self.report_source_warning(
                W::Overflow,
                format!(
                    "integer overflow in expression of type '{}' results in '{}'",
                    gcc_format_type_name(&ty),
                    Integer::Signed(wrapped).converted(bits, true).text()
                ),
                span,
            );
        }
    }

    fn warn_shift(&self, op: BinOp, a: &Expr, b: &Expr, span: Span) {
        if self.unevaluated_depth.get() != 0 || self.div_zero_quiet.get() != 0 {
            return;
        }
        let interested = [
            W::ShiftNegativeValue,
            W::ShiftOverflow,
            W::ShiftCountNegative,
            W::ShiftCountOverflow,
        ];
        if !interested.iter().any(|&k| self.warning_on(k, span)) {
            return;
        }
        let Some(ty) = self.expr_type_checker().infer_expr_ctype(a) else {
            return;
        };
        let (ty, vector) = match ty {
            CType::Vector(inner, _) | CType::ExtVector(inner, _) => (*inner, true),
            ty => (self.promoted_binary_operand(a, &ty).0, false),
        };
        if !ty.is_integer() {
            return;
        }
        let bits = (ty.size_ctx(&*self.result.type_context.borrow_struct_layouts()) * 8) as u32;
        let left = self.diagnostic_constant(a).and_then(|v| v.to_i128());
        if op == BinOp::Shl
            && ty.is_signed()
            && !self.wrap_signed_overflow
            && left.is_some_and(|n| n < 0)
            && self.warning_on(W::ShiftNegativeValue, span)
        {
            self.diagnostics.borrow_mut().warning_with_kind(
                "left shift of negative value",
                span,
                W::ShiftNegativeValue,
            );
        }
        let Some(count) = self.diagnostic_constant(b).and_then(|v| v.to_i128()) else {
            return;
        };
        let direction = if op == BinOp::Shl { "left" } else { "right" };
        if count < 0 {
            self.diagnostics.borrow_mut().warning_with_kind(
                format!("{direction} shift count is negative"),
                span,
                W::ShiftCountNegative,
            );
        } else if count >= i128::from(bits) {
            let width = if vector { "vector element" } else { "type" };
            self.diagnostics.borrow_mut().warning_with_kind(
                format!("{direction} shift count >= width of {width}"),
                span,
                W::ShiftCountOverflow,
            );
        } else if op == BinOp::Shl
            && ty.is_signed()
            && !self.wrap_signed_overflow
            && !vector
            && self.warning_on(W::ShiftOverflow, span)
            && (!self.pre_c99
                || self
                    .diagnostics
                    .borrow()
                    .warning_explicitly_requested_at(W::ShiftOverflow, span))
            && let Some(value) = left
        {
            let significant = if value < 0 {
                128 - (!value).leading_zeros()
            } else {
                128 - value.leading_zeros()
            };
            let required = significant + 1 + count as u32;
            let level = self.diagnostics.borrow().shift_overflow_level_at(span);
            if required > bits
                && (required > bits + 1 || level >= 2 || value == -(1_i128 << (bits - 1)))
            {
                self.diagnostics.borrow_mut().warning_with_kind(
                    format!("result of '{value} << {count}' requires {required} bits to represent, but '{}' only has {bits} bits",gcc_format_type_name(&ty)), span,W::ShiftOverflow);
            }
        }
    }

    pub(super) fn warn_pointer_arithmetic(&self, expr: &Expr, span: Span) {
        if !self.warning_on(W::PointerArith, span) {
            return;
        }
        let Some(ty) = self.expr_type_checker().infer_expr_ctype(expr) else {
            return;
        };
        let message = match ty.decayed_value_ctype() {
            CType::Pointer(inner, _) if *inner == CType::Void => {
                Some("pointer of type 'void *' used in arithmetic")
            }
            CType::Pointer(inner, _) if matches!(*inner, CType::Function(_)) => {
                Some("pointer to a function used in arithmetic")
            }
            _ => None,
        };
        if let Some(message) = message {
            self.diagnostics
                .borrow_mut()
                .warning_with_kind(message, span, W::PointerArith);
        }
    }

    pub(super) fn warn_expression_unary(&self, op: UnaryOp, operand: &Expr, span: Span) {
        if matches!(op, UnaryOp::PreInc | UnaryOp::PreDec)
            && self.warning_on(W::PointerArith, span)
            && matches!(self.expr_type_checker().infer_expr_ctype(operand),Some(CType::Pointer(t,_)) if *t==CType::Void || matches!(*t,CType::Function(_)))
        {
            self.diagnostics.borrow_mut().warning_with_kind(
                if op == UnaryOp::PreInc {
                    "wrong type argument to increment"
                } else {
                    "wrong type argument to decrement"
                },
                span,
                W::PointerArith,
            );
        }
        if op == UnaryOp::LogicalNot {
            self.warn_boolean_context(operand);
        }
        if matches!(op, UnaryOp::BitNot | UnaryOp::PreInc | UnaryOp::PreDec)
            && self.warning_on(W::BoolOperation, span)
            && self.boolean_for_warning(operand)
        {
            let message = match op {
                UnaryOp::BitNot => Some("'~' on a boolean expression"),
                UnaryOp::PreInc => Some("increment of a boolean expression"),
                UnaryOp::PreDec => Some("decrement of a boolean expression"),
                _ => None,
            };
            if let Some(message) = message {
                self.diagnostics.borrow_mut().warning_with_kind(
                    message,
                    operand.span(),
                    W::BoolOperation,
                );
            }
        }
    }

    fn nonnull_address_name<'a>(&self, expr: &'a Expr) -> Option<&'a str> {
        if self.expression_from_macro(expr) {
            return None;
        }
        let mut expr = expr;
        while let Expr::Cast(spec, inner, _, _) = expr {
            if !matches!(self.type_spec_to_ctype(spec), CType::Pointer(..)) {
                return None;
            }
            expr = inner;
        }
        let (name, explicit) = match expr {
            Expr::Identifier(name, _) => (name, false),
            Expr::AddressOf(inner, _) => match &**inner {
                Expr::Identifier(name, _) => (name, true),
                Expr::MemberAccess(_, name, _) | Expr::PointerMemberAccess(_, name, _) => {
                    return Some(name);
                }
                _ => return None,
            },
            _ => return None,
        };
        if self.weak_symbols.contains(name) {
            return None;
        }
        let symbol = self.symbol_table.lookup(name)?;
        (explicit || matches!(symbol.ty, CType::Array(..) | CType::Function(_))).then_some(name)
    }

    fn only_boolean_operands(&self, expr: &Expr) -> bool {
        match expr {
            Expr::BinaryOp(op, ..) if op.is_comparison() => true,
            Expr::BinaryOp(_, a, b, _) => {
                self.only_boolean_operands(a) && self.only_boolean_operands(b)
            }
            Expr::UnaryOp(_, inner, _) => self.only_boolean_operands(inner),
            _ => self.boolean_for_warning(expr),
        }
    }

    fn note_address_declaration(&self, name: &str) {
        if let Some((_, binding)) = self.symbol_table.diagnostic_binding(name) {
            self.diagnostics
                .borrow_mut()
                .note(format!("'{name}' declared here"), binding.span);
        }
    }

    pub(super) fn warn_boolean_context(&self, expr: &Expr) {
        self.warn_nonnull_comparison(expr, expr.span());

        if self.warning_on(W::Address, expr.span())
            && let Some(name) = self.nonnull_address_name(expr)
        {
            if self.report_source_warning(
                W::Address,
                format!("the address of '{name}' will always evaluate as 'true'"),
                expr.span(),
            ) {
                self.note_address_declaration(name);
            }
        }
        // Other shapes cannot produce this warning. In particular, do not
        // repeatedly constant-fold every prefix of a flat &&/|| chain.
        if !matches!(
            expr,
            Expr::BinaryOp(BinOp::Mul | BinOp::Shl, ..) | Expr::Conditional(..)
        ) || !self.warning_on(W::IntInBoolContext, expr.span())
            || self.expression_from_macro(expr)
        {
            return;
        }
        // This is a source-shape warning, not an optimization remark. A
        // constant selected arm does not make a runtime operand in the other
        // arm disappear from the diagnostic (`0 ? x * 0 : 3`, GCC 16.2).
        if self.integer_for_warning(expr).is_some()
            && self.expr_type_checker().has_integer_constant_form(expr)
        {
            return;
        }
        let message = match expr {
            Expr::BinaryOp(BinOp::Mul, _, _, _) => {
                Some("'*' in boolean context, suggest '&&' instead")
            }
            Expr::BinaryOp(BinOp::Shl, _, _, _) => {
                Some("'<<' in boolean context, did you mean '<'?")
            }
            Expr::Conditional(_, a, b, _)
                if self
                    .integer_for_warning(a)
                    .is_some_and(|n| n != 0 && n != 1)
                    || self
                        .integer_for_warning(b)
                        .is_some_and(|n| n != 0 && n != 1) =>
            {
                Some(
                    if self.integer_for_warning(a).is_some_and(|n| n != 0)
                        && self.integer_for_warning(b).is_some_and(|n| n != 0)
                    {
                        "'?:' using integer constants in boolean context, the expression will always evaluate to 'true'"
                    } else {
                        "'?:' using integer constants in boolean context"
                    },
                )
            }
            _ => None,
        };
        if let Some(message) = message {
            self.diagnostics.borrow_mut().warning_with_kind(
                message,
                expr.span(),
                W::IntInBoolContext,
            );
        }
    }

    fn logical_range_message(&self, op: BinOp, a: &Expr, b: &Expr) -> Option<String> {
        let (Expr::BinaryOp(ca, xa, ya, _), Expr::BinaryOp(cb, xb, yb, _)) = (a, b) else {
            return None;
        };
        if !IntegerComparison::accepts(*ca)
            || !IntegerComparison::accepts(*cb)
            || !same_expression(xa, xb)
            || self.has_side_effects(xa)
        {
            return None;
        }
        let (va, vb) = (self.integer_for_warning(ya)?, self.integer_for_warning(yb)?);
        let ty = self.expr_type_checker().infer_expr_ctype(xa)?;
        if !ty.is_integer() {
            return None;
        }
        // Use the actual source value domain, including narrow bit-fields and
        // _Bool, but convert each predicate independently. Its common type can
        // differ from the other predicate's (e.g. x < 1U || x > -1).
        let checker = self.expr_type_checker();
        let bits = if ty == CType::Bool {
            1
        } else {
            checker.expr_bitfield_width(xa).unwrap_or(
                (ty.size_ctx(&*self.result.type_context.borrow_struct_layouts()) * 8) as u32,
            )
        };
        if bits == 0 || bits >= 127 {
            return None;
        }
        let domain = if ty.is_signed() {
            (-(1_i128 << (bits - 1)), (1_i128 << (bits - 1)) - 1)
        } else {
            (0, (1_i128 << bits) - 1)
        };
        let promoted = checker.bitfield_promoted_ctype(xa, &ty);
        let predicate = |op, constant: &Expr, value| {
            let constant_ty = checker.infer_expr_ctype(constant)?;
            if !constant_ty.is_integer() {
                return None;
            }
            let common = CType::usual_arithmetic_conversion(&promoted, &constant_ty);
            let bits =
                (common.size_ctx(&*self.result.type_context.borrow_struct_layouts()) * 8) as u32;
            // GCC does not diagnose the negative preimage of an out-of-range
            // unsigned endpoint (x == UINT_MAX versus x == -1). The proof
            // helper supports it, but do not broaden the source-warning policy.
            if ty.is_signed() && common.is_unsigned() && !(domain.0..=domain.1).contains(&value) {
                return None;
            }
            IntegerComparison::new(op, value, bits, common.is_unsigned())
        };
        let relation = super::integer_range::relation(
            domain,
            predicate(*ca, ya, va)?,
            predicate(*cb, yb, vb)?,
        )?;
        let word = if op == BinOp::LogicalAnd { "and" } else { "or" };
        match relation {
            // Signed x < 3 and x <= 2 are equivalent, but GCC suppresses this
            // spelling pair rather than warning after its canonicalization.
            Relation::Equal if !ty.is_signed() || (ca == cb && va == vb) => {
                Some(format!("logical '{word}' of equal expressions"))
            }
            Relation::Disjoint | Relation::Complementary if op == BinOp::LogicalAnd => {
                Some("logical 'and' of mutually exclusive tests is always false".into())
            }
            Relation::Exhaustive | Relation::Complementary if op == BinOp::LogicalOr => {
                Some("logical 'or' of collectively exhaustive tests is always true".into())
            }
            _ => None,
        }
    }
}
