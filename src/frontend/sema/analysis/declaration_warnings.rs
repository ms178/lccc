//! Lexically bound declaration diagnostics. Use records live in SymbolTable's
//! scopes, so a block extern can inherit the linked declaration while an object,
//! parameter or nested function of the same name cannot acquire its attributes.
use super::SemanticAnalyzer;
use crate::common::declaration_use::DeclarationUse;
use crate::common::error::WarningKind;
use crate::common::fx_hash::FxHashMap;
use crate::common::source::Span;
use crate::common::symbol_table::{BindingDiagnostics, BindingKind};
use crate::common::types::CType;
use crate::frontend::parser::ast::{
    Expr, ExternalDecl, FunctionDef, ParamDecl, TranslationUnit, TypeSpecifier,
};

impl SemanticAnalyzer {
    pub(super) fn record_binding(
        &mut self,
        name: &str,
        span: Span,
        kind: BindingKind,
        linked: bool,
        use_attrs: &DeclarationUse,
    ) {
        self.symbol_table.declare_diagnostics(
            name,
            BindingDiagnostics {
                span,
                kind,
                linked,
                use_attrs: use_attrs.clone(),
            },
        );
        if let Some((_, binding)) = self.symbol_table.diagnostic_binding(name) {
            let attrs = binding.use_attrs.callable_attributes();
            if let Some(symbol) = self.symbol_table.lookup_mut(name) {
                symbol.ty.apply_callable_attributes(&attrs);
            }
        }
    }

    pub(super) fn warn_shadow(&self, name: &str, ty: &CType, span: Span) {
        if self.symbol_table.at_file_scope()
            || !self
                .diagnostics
                .borrow()
                .warning_enabled_at(WarningKind::Shadow, span)
        {
            return;
        }
        let Some((depth, old)) = self.symbol_table.diagnostic_binding(name) else {
            return;
        };
        if depth + 1 == self.symbol_table.depth() {
            return;
        }
        // GCC does not warn for an ordinary variable hiding a file-scope
        // function, but does for a function-pointer variable hiding it.
        let callable = matches!(ty, CType::Function(_))
            || matches!(ty, CType::Pointer(inner, _) if matches!(&**inner, CType::Function(_)));
        if old.kind == BindingKind::Function && depth == 0 && !callable {
            return;
        }
        let what = if old.kind == BindingKind::Parameter {
            "a parameter"
        } else if depth == 0 && old.kind != BindingKind::Enumerator {
            "a global declaration"
        } else {
            "a previous local"
        };
        let mut diagnostics = self.diagnostics.borrow_mut();
        let before = diagnostics.error_count() + diagnostics.warning_count();
        diagnostics.warning_with_kind(
            format!("declaration of '{name}' shadows {what}"),
            span,
            WarningKind::Shadow,
        );
        if diagnostics.error_count() + diagnostics.warning_count() > before {
            diagnostics.note("shadowed declaration is here", old.span);
        }
    }

    pub(super) fn diagnose_declaration_use(&mut self, name: &str, span: Span) {
        let Some((_, binding)) = self.symbol_table.diagnostic_binding(name) else {
            return;
        };
        if binding.kind == BindingKind::Function
            && binding.linked
            && !(self.function_nesting_stack.len() == 1
                && self
                    .function_nesting_stack
                    .last()
                    .is_some_and(|own| own == name))
        {
            self.referenced_functions.insert(name.to_owned());
        }
        let attrs = &binding.use_attrs;
        let (state, message, unavailable) = if let Some(message) = &attrs.unavailable {
            ("unavailable", message, true)
        } else if let Some(message) = &attrs.deprecated {
            ("deprecated", message, false)
        } else {
            return;
        };
        let mut text = format!("'{name}' is {state}");
        if !message.is_empty() {
            text.push_str(": ");
            text.push_str(message);
        }
        let mut diagnostics = self.diagnostics.borrow_mut();
        let before = diagnostics.error_count() + diagnostics.warning_count();
        if unavailable {
            diagnostics.error(text, span);
        } else {
            diagnostics.warning_with_kind(text, span, WarningKind::DeprecatedDeclarations);
        }
        if diagnostics.error_count() + diagnostics.warning_count() > before {
            diagnostics.note("declared here", binding.span);
        }
    }

    pub(super) fn warn_discarded_result(&self, callee: &Expr, span: Span) {
        if self.unevaluated_depth.get() != 0
            || self.div_zero_quiet.get() != 0
            || !self
                .diagnostics
                .borrow()
                .warning_enabled_at(WarningKind::UnusedResult, span)
        {
            return;
        }
        let Some(ty) = self.expr_type_checker().infer_expr_ctype(callee) else {
            return;
        };
        let Some(ft) = ty.get_function_type() else {
            return;
        };
        if ft.return_type == CType::Void
            || !ft
                .diagnostics
                .as_ref()
                .is_some_and(|d| d.warn_unused_result)
        {
            return;
        }
        let mut root = callee;
        while let Expr::Deref(inner, _) | Expr::AddressOf(inner, _) | Expr::Cast(_, inner, _, _) =
            root
        {
            root = inner;
        }
        let subject = match root {
            Expr::Identifier(name, _)
                if self
                    .symbol_table
                    .lookup(name)
                    .is_some_and(|s| matches!(s.ty, CType::Function(_))) =>
            {
                format!("'{name}'")
            }
            _ => "function".to_owned(),
        };
        self.diagnostics.borrow_mut().warning_with_kind(
            format!(
                "ignoring return value of {subject} declared with attribute 'warn_unused_result'"
            ),
            if matches!(callee, Expr::Identifier(..)) {
                callee.span()
            } else {
                span
            },
            WarningKind::UnusedResult,
        );
    }

    /// A typedef's function-type result contract is inherited by its users;
    /// its deprecated/unavailable declaration annotation is NOT. Lookup is
    /// lexical, so a local typedef can shadow an attributed global alias.
    pub(super) fn use_attributes_for_type(
        &self,
        spec: &TypeSpecifier,
        written: &DeclarationUse,
    ) -> DeclarationUse {
        let mut attrs = written.clone();
        if let TypeSpecifier::TypedefName(name) = crate::common::qualifiers::base_specifier(spec)
            && let Some((_, binding)) = self.symbol_table.diagnostic_binding(name)
            && binding.kind == BindingKind::Typedef
        {
            attrs.warn_unused_result |= binding.use_attrs.warn_unused_result;
        }
        attrs
    }

    pub(super) fn check_result_attribute(&self, attrs: &DeclarationUse, ty: &CType, span: Span) {
        self.check_callable_attribute_arguments(&attrs.callable, ty, span);
        if !attrs.warn_unused_result {
            return;
        }
        let mut ty = ty;
        while let CType::Pointer(inner, _) = ty {
            ty = inner;
        }
        let message = match ty {
            CType::Function(ft) if matches!(ft.return_type, CType::Void) => {
                Some("'warn_unused_result' attribute ignored")
            }
            CType::Function(_) => None,
            _ => Some("'warn_unused_result' attribute only applies to function types"),
        };
        if let Some(message) = message {
            self.diagnostics
                .borrow_mut()
                .warning_with_kind(message, span, WarningKind::Attributes);
        }
    }

    pub(super) fn record_function_binding(&mut self, func: &FunctionDef, linked: bool) {
        if let Some(symbol) = self.symbol_table.lookup(&func.name) {
            self.check_result_attribute(
                &func.attrs.use_attrs,
                &symbol.ty,
                func.name_span.unwrap_or(func.span),
            );
        }
        self.record_binding(
            &func.name,
            func.name_span.unwrap_or(func.span),
            BindingKind::Function,
            linked,
            &func.attrs.use_attrs,
        );
    }

    pub(super) fn analyze_parameter_bounds(&mut self, param: &ParamDecl) {
        for expr in &param.vla_size_exprs {
            self.analyze_expr(expr);
        }
        // The outer array dimension has already adjusted to a pointer; inner
        // dimensions still live in the type. These are evaluated at definition
        // entry, not prototype declarations or a nested function-pointer list.
        let mut spec = &param.type_spec;
        loop {
            match spec {
                TypeSpecifier::Array(inner, bound) => {
                    if let Some(expr) = bound {
                        self.analyze_expr(expr);
                    }
                    spec = inner;
                }
                TypeSpecifier::Pointer(inner, _) => spec = inner,
                _ => break,
            }
        }
    }

    pub(super) fn warn_unused_functions(&self, tu: &TranslationUnit) {
        if !self
            .diagnostics
            .borrow()
            .warning_enabled(WarningKind::UnusedFunction)
        {
            return;
        }
        struct Candidate {
            span: Span,
            internal: bool,
            defined: bool,
            exempt: bool,
            inline: bool,
        }
        let mut candidates: FxHashMap<&str, Candidate> = FxHashMap::default();
        let mut order = Vec::new();
        for decl in &tu.decls {
            match decl {
                ExternalDecl::FunctionDef(f) => {
                    let c = candidates.entry(&f.name).or_insert_with(|| {
                        order.push(f.name.as_str());
                        Candidate {
                            span: f.span,
                            internal: false,
                            defined: false,
                            exempt: false,
                            inline: false,
                        }
                    });
                    c.span = f.name_span.unwrap_or(f.span);
                    c.internal |= f.attrs.is_static();
                    c.defined = true;
                    c.inline |= f.attrs.is_inline();
                    c.exempt |= f.attrs.maybe_unused
                        || f.attrs.is_used()
                        || f.attrs.is_constructor()
                        || f.attrs.is_destructor();
                }
                ExternalDecl::Declaration(d) => {
                    for f in &d.declarators {
                        if !crate::frontend::parser::ast::DerivedDeclarator::declares_function(
                            &f.derived,
                        ) {
                            continue;
                        }
                        let c = candidates.entry(&f.name).or_insert_with(|| {
                            order.push(f.name.as_str());
                            Candidate {
                                span: f.span,
                                internal: false,
                                defined: false,
                                exempt: false,
                                inline: false,
                            }
                        });
                        c.internal |= d.is_static();
                        c.inline |= d.is_inline();
                        c.defined |=
                            f.attrs.alias_target.is_some() || f.attrs.ifunc_target.is_some();
                        c.exempt |= f.attrs.is_maybe_unused()
                            || f.attrs.is_used()
                            || f.attrs.is_constructor()
                            || f.attrs.is_destructor();
                    }
                }
                _ => {}
            }
        }
        for name in order {
            let c = &candidates[name];
            if !c.internal || c.exempt || self.referenced_functions.contains(name) {
                continue;
            }
            let message = if !c.defined {
                format!("'{name}' declared 'static' but never defined")
            } else if c.inline {
                continue;
            } else {
                format!("'{name}' defined but not used")
            };
            self.diagnostics.borrow_mut().warning_with_kind(
                message,
                c.span,
                WarningKind::UnusedFunction,
            );
        }
    }
}
