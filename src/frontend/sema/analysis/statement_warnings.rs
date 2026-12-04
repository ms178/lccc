//! Control-flow spelling diagnostics. These inspect source ASTs, never folded
//! CFGs, so intentional braces and side effects remain available as controls.
use super::SemanticAnalyzer;
use super::expression_warnings::{expression_key, same_expression};
use crate::common::error::WarningKind as W;
use crate::common::fx_hash::FxHashMap;
use crate::frontend::parser::ast::{BlockItem, Expr, Stmt};

fn same_statement(a: &Stmt, b: &Stmt) -> bool {
    let mut work = vec![(a, b)];
    while let Some((a, b)) = work.pop() {
        match (a, b) {
            (Stmt::Return(a, _), Stmt::Return(b, _)) | (Stmt::Expr(a), Stmt::Expr(b)) => {
                match (a, b) {
                    (Some(a), Some(b)) if same_expression(a, b) => {}
                    (None, None) => {}
                    _ => return false,
                }
            }
            (Stmt::Break(a, _), Stmt::Break(b, _))
            | (Stmt::Continue(a, _), Stmt::Continue(b, _))
                if a == b => {}
            (Stmt::Goto(a, _), Stmt::Goto(b, _)) if a == b => {}
            (Stmt::Compound(a), Stmt::Compound(b)) if a.items.len() == b.items.len() => {
                for (a, b) in a.items.iter().zip(&b.items) {
                    let (BlockItem::Statement(a), BlockItem::Statement(b)) = (a, b) else {
                        return false;
                    };
                    work.push((a, b));
                }
            }
            _ => return false,
        }
    }
    true
}

impl SemanticAnalyzer {
    pub(super) fn warn_statement_shape(&self, stmt: &Stmt) {
        let Stmt::If(cond, then, otherwise, span) = stmt else {
            return;
        };
        if self.warning_on(W::DuplicatedBranches, *span)
            && let Some(otherwise) = otherwise
            && !matches!(&**otherwise, Stmt::If(..))
            && !self.expression_from_macro(cond)
            && same_statement(then, otherwise)
        {
            self.diagnostics.borrow_mut().warning_with_kind(
                "this condition has identical branches",
                *span,
                W::DuplicatedBranches,
            );
        }
        if !self.warning_on(W::DuplicatedCond, *span)
            || self.checked_if_chains.borrow().contains(span)
        {
            return;
        }
        let mut seen: FxHashMap<u64, Vec<&Expr>> = FxHashMap::default();
        let mut next = Some(stmt);
        while let Some(Stmt::If(current, _, otherwise, span)) = next {
            self.checked_if_chains.borrow_mut().insert(*span);
            if !self.has_side_effects(current) && !self.expression_from_macro(current) {
                let bucket = seen.entry(expression_key(current)).or_default();
                if let Some(old) = bucket.iter().find(|old| same_expression(old, current)) {
                    if self.report_source_warning(
                        W::DuplicatedCond,
                        "duplicated 'if' condition",
                        current.span(),
                    ) {
                        self.diagnostics
                            .borrow_mut()
                            .note("previously used here", old.span());
                    }
                } else {
                    bucket.push(current);
                }
            }
            next = otherwise.as_deref();
        }
    }

    pub(super) fn warn_conditional_branches(
        &self,
        a: &Expr,
        b: &Expr,
        span: crate::common::source::Span,
    ) {
        if self.warning_on(W::DuplicatedBranches, span)
            && !self.expression_from_macro(a)
            && !self.expression_from_macro(b)
            && same_expression(a, b)
        {
            self.diagnostics.borrow_mut().warning_with_kind(
                "this condition has identical branches",
                span,
                W::DuplicatedBranches,
            );
        }
    }
}
