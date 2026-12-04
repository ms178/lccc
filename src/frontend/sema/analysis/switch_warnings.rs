//! Enum-switch coverage is collected during the lexical walk. A later AST walk
//! cannot resolve a case's block-scoped constants, and including a nested
//! switch's labels would hide precisely the omissions this diagnostic reports.
use super::{SemanticAnalyzer, integer_value_in_type};
use crate::common::error::WarningKind;
use crate::common::source::Span;
use crate::common::types::{CType, EnumType};
use crate::frontend::parser::ast::{Expr, Label};

pub(super) struct SwitchCoverage {
    enumeration: Option<EnumType>,
    span: Span,
    constant: Option<i128>,
    cases: Vec<(i128, i128, Span)>,
    default: bool,
}

impl SemanticAnalyzer {
    pub(super) fn begin_switch_diagnostics(&mut self, expr: &Expr, span: Span) {
        let enabled = {
            let d = self.diagnostics.borrow();
            d.warning_enabled_at(WarningKind::Switch, span)
                || d.warning_enabled_at(WarningKind::SwitchEnum, span)
        };
        let enumeration = if enabled {
            match self.expr_type_checker().infer_expr_ctype(expr) {
                Some(CType::Enum(e)) => Some(e),
                _ => None,
            }
        } else {
            None
        };
        let constant = enumeration.as_ref().and_then(|e| {
            self.eval_const_expr_value(expr)?
                .to_i128()
                .map(|v| integer_value_in_type(v, &e.compatible_ctype()))
        });
        self.switch_diagnostics.push(SwitchCoverage {
            enumeration,
            span,
            constant,
            cases: Vec::new(),
            default: false,
        });
    }

    pub(super) fn record_switch_label(&mut self, label: &Label) {
        let Some(ty) = self
            .switch_diagnostics
            .last()
            .and_then(|s| s.enumeration.as_ref())
            .map(EnumType::compatible_ctype)
        else {
            return;
        };
        let ty = ty.integer_promoted();
        let value = |e: &Expr| {
            self.eval_const_expr_value(e)?
                .to_i128()
                .map(|v| integer_value_in_type(v, &ty))
        };
        let record = match label {
            Label::Case(e, span) => value(e).map(|v| (v, v, *span)),
            Label::CaseRange(a, b, span) => value(a).zip(value(b)).map(|(a, b)| (a, b, *span)),
            _ => None,
        };
        if let Some(coverage) = self.switch_diagnostics.last_mut() {
            coverage.default |= matches!(label, Label::Default(_));
            if let Some(record) = record {
                coverage.cases.push(record);
            }
        }
    }

    pub(super) fn finish_switch_diagnostics(&mut self) {
        let Some(mut coverage) = self.switch_diagnostics.pop() else {
            return;
        };
        let Some(enumeration) = coverage.enumeration else {
            return;
        };
        let ordinary = self
            .diagnostics
            .borrow()
            .warning_enabled_at(WarningKind::Switch, coverage.span);
        let exhaustive = self
            .diagnostics
            .borrow()
            .warning_enabled_at(WarningKind::SwitchEnum, coverage.span);
        if !ordinary && !exhaustive {
            return;
        }
        coverage.cases.sort_by_key(|&(a, b, _)| (a, b));
        // Merge the coverage intervals. Even malformed overlapping ranges stay
        // bounded, and the number of enum variants never multiplies by the
        // number of labels (O((N+M) log M), not O(N*M)).
        let mut intervals: Vec<(i128, i128)> = Vec::new();
        for &(low, high, _) in &coverage.cases {
            if high < low {
                continue;
            }
            if let Some(last) = intervals.last_mut()
                && low <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(high);
            } else {
                intervals.push((low, high));
            }
        }
        let underlying = enumeration.compatible_ctype();
        let promoted = underlying.integer_promoted();
        let mut values: Vec<i128> = enumeration
            .variants
            .iter()
            .map(|(_, v)| integer_value_in_type(i128::from(*v), &underlying))
            .collect();
        if !coverage.default || exhaustive {
            let kind = if ordinary && !coverage.default {
                WarningKind::Switch
            } else {
                WarningKind::SwitchEnum
            };
            for ((name, _), &value) in enumeration.variants.iter().zip(&values) {
                if enumeration
                    .identity
                    .and_then(|id| self.unused_enumerators.get(&id))
                    .is_some_and(|names| names.contains(name))
                {
                    continue;
                }

                if coverage.constant.is_some_and(|c| c != value) {
                    continue;
                }
                let value = integer_value_in_type(value, &promoted);
                let end = intervals.partition_point(|&(low, _)| low <= value);
                if end == 0 || intervals[end - 1].1 < value {
                    self.diagnostics.borrow_mut().warning_with_kind(
                        format!("enumeration value '{name}' not handled in switch"),
                        coverage.span,
                        kind,
                    );
                }
            }
        }
        values
            .iter_mut()
            .for_each(|v| *v = integer_value_in_type(*v, &promoted));
        values.sort_unstable();
        let kind = if ordinary {
            WarningKind::Switch
        } else {
            WarningKind::SwitchEnum
        };
        for (low, high, span) in coverage.cases {
            for (value, bound) in [(low, "lower"), (high, "upper")] {
                if bound == "upper" && low == high {
                    continue;
                }
                if values.binary_search(&value).is_ok() {
                    continue;
                }
                if enumeration.variants.is_empty() {
                    continue;
                }
                let message = if let Some(name) = &enumeration.name {
                    format!("case value '{value}' not in enumerated type 'enum {name}'")
                } else {
                    format!("case value '{value}' not in enumerated type")
                };
                self.diagnostics
                    .borrow_mut()
                    .warning_with_kind(message, span, kind);
            }
        }
    }
}
