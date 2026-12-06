//! Source-level type and callable contracts. These do not license optimizer
//! assumptions: warnings and hard use constraints share lexical type records.
use super::{SemanticAnalyzer, expression_warnings::same_expression, gcc_format_type_name};
use crate::common::error::WarningKind as W;
use crate::common::source::Span;
use crate::common::types::{CType, ctypes_compatible};
use crate::frontend::parser::ast::{Expr, SizeofArg};

impl SemanticAnalyzer {
    pub(super) fn check_callable_attribute_arguments(
        &self,
        attrs: &crate::common::declaration_use::CallableAttributes,
        ty: &CType,
        span: Span,
    ) {
        if attrs.nonnull.is_none() && attrs.formats.is_empty() && attrs.format_arg.is_none() {
            return;
        }
        let Some(ft) = ty.get_function_type() else {
            for (name, present) in [
                ("nonnull", attrs.nonnull.is_some()),
                ("format", !attrs.formats.is_empty()),
                ("format_arg", attrs.format_arg.is_some()),
            ] {
                if present {
                    self.report_source_warning(
                        W::Attributes,
                        format!("'{name}' attribute only applies to function types"),
                        span,
                    );
                }
            }
            return;
        };
        if let Some(indices) = &attrs.nonnull {
            for &index in indices {
                let text = if index == 0 {
                    Some("'nonnull' attribute argument value '0' does not refer to a function parameter".to_owned())
                } else if index > ft.params.len() {
                    Some(format!(
                        "'nonnull' attribute argument value '{index}' exceeds the number of function parameters {}",
                        ft.params.len()
                    ))
                } else if !matches!(ft.params[index - 1].0, CType::Pointer(..)) {
                    Some(format!(
                        "'nonnull' attribute argument value '{index}' refers to parameter type '{}'",
                        gcc_format_type_name(&ft.params[index - 1].0)
                    ))
                } else {
                    None
                };
                if let Some(text) = text {
                    self.report_source_warning(W::Attributes, text, span);
                }
            }
        }
        let character_pointer =
            |ty: &CType| matches!(ty,CType::Pointer(inner,_) if inner.is_char_type());
        for contract in &attrs.formats {
            let index = contract.format_index;
            if index == 0 || index > ft.params.len() {
                self.report_source_warning(W::Attributes, if index==0 {
                    "'format' attribute argument 2 value '0' does not refer to a function parameter".to_owned()
                } else { format!("'format' attribute argument 2 value '{index}' exceeds the number of function parameters {}",ft.params.len()) },span);
                continue;
            }
            let error = if !character_pointer(&ft.params[index - 1].0) {
                Some(format!(
                    "'format' attribute argument 2 value '{index}' refers to parameter type '{}'",
                    gcc_format_type_name(&ft.params[index - 1].0)
                ))
            } else if contract.first_argument > 0 && !ft.variadic {
                Some(format!(
                    "'format' attribute argument 3 value '{}' does not refer to a variable argument list",
                    contract.first_argument
                ))
            } else if contract.first_argument > 0 && contract.first_argument != ft.params.len() + 1
            {
                Some("argument to be formatted is not '...'".to_owned())
            } else {
                None
            };
            if let Some(error) = error {
                self.diagnostics.borrow_mut().error(error, span);
            }
        }
        if let Some(index) = attrs.format_arg {
            if index == 0 || index > ft.params.len() {
                self.report_source_warning(W::Attributes, if index==0 {
                    "'format_arg' attribute argument value '0' does not refer to a function parameter".to_owned()
                } else { format!("'format_arg' attribute argument value '{index}' exceeds the number of function parameters {}",ft.params.len()) },span);
                return;
            }
            let error = if !character_pointer(&ft.params[index - 1].0) {
                Some(format!(
                    "'format_arg' attribute argument value '{index}' refers to parameter type '{}'",
                    gcc_format_type_name(&ft.params[index - 1].0)
                ))
            } else if !character_pointer(&ft.return_type) {
                Some("function does not return string type".to_owned())
            } else {
                None
            };
            if let Some(error) = error {
                self.diagnostics.borrow_mut().error(error, span);
            }
        }
    }

    fn sizeof_type(&self, arg: &SizeofArg) -> Option<CType> {
        match arg {
            SizeofArg::Expr(e) => self.expr_type_checker().infer_expr_ctype(e),
            SizeofArg::Type(t) => Some(self.type_spec_to_ctype(t)),
        }
    }
    pub(super) fn warn_sizeof_division(&self, a: &Expr, b: &Expr, span: Span) {
        if !self.warning_on(W::SizeofPointerDiv, span) {
            return;
        }
        let (Expr::Sizeof(a, _), Expr::Sizeof(b, _)) = (a, b) else {
            return;
        };
        // The adjusted-array diagnostic owns this occurrence; GCC does not
        // also issue pointer-div, even if the array-argument warning is off.
        if let SizeofArg::Expr(Expr::Identifier(name, _)) = &**a
            && self
                .symbol_table
                .diagnostic_binding(name)
                .is_some_and(|(_, b)| self.array_parameter_spans.contains(&b.span))
        {
            return;
        }
        let (Some(CType::Pointer(inner, quals)), Some(element)) =
            (self.sizeof_type(a), self.sizeof_type(b))
        else {
            return;
        };
        if *inner != element {
            return;
        }
        let pointer = CType::Pointer(inner, quals);
        if self.report_source_warning(W::SizeofPointerDiv,
            format!("division 'sizeof ({}) / sizeof ({})' does not compute the number of array elements",gcc_format_type_name(&pointer),gcc_format_type_name(&element)),span)
            && let SizeofArg::Expr(Expr::Identifier(name,_))=&**a
            && let Some((_,binding))=self.symbol_table.diagnostic_binding(name) {
            self.diagnostics.borrow_mut().note("first 'sizeof' operand was declared here",binding.span);
        }
    }
    pub(super) fn warn_sizeof_array_parameter(&self, expr: &Expr, span: Span) {
        if !self.warning_on(W::SizeofArrayArgument, span) {
            return;
        }
        let Expr::Identifier(name, _) = expr else {
            return;
        };
        let Some((_, binding)) = self.symbol_table.diagnostic_binding(name) else {
            return;
        };
        if !self.array_parameter_spans.contains(&binding.span) {
            return;
        }
        let Some(ty) = self.expr_type_checker().infer_expr_ctype(expr) else {
            return;
        };
        if self.report_source_warning(
            W::SizeofArrayArgument,
            format!(
                "'sizeof' on array function parameter '{name}' will return size of '{}'",
                gcc_format_type_name(&ty)
            ),
            span,
        ) {
            self.diagnostics
                .borrow_mut()
                .note("declared here", binding.span);
        }
    }
    pub(super) fn warn_memory_size(&self, name: &str, args: &[Expr], span: Span) {
        if !self.warning_on(W::SizeofPointerMemaccess, span) || args.len() < 3 {
            return;
        }
        if !name.starts_with("__builtin_")
            && !self.builtin_policy.recognizes_unprefixed_builtin(name)
        {
            return;
        }
        let name = name.strip_prefix("__builtin_").unwrap_or(name);
        if !matches!(
            name,
            "memcpy" | "memmove" | "memset" | "memcmp" | "strncpy" | "strncat"
        ) {
            return;
        }
        let Expr::Sizeof(size, _) = &args[2] else {
            return;
        };
        let Some(size_ty @ CType::Pointer(..)) = self.sizeof_type(size) else {
            return;
        };
        // A pointer may be the OBJECT being copied, not the accidental size
        // of a buffer pointer: memcpy(&p, bytes, sizeof p), or the reverse.
        // Check both object types before diagnosing either buffer's type.
        // This is a type-compatibility test, not equal pointer sizes (which
        // would silence real mistakes involving unrelated pointer types).
        let checker = self.expr_type_checker();
        for arg in args.iter().take(if name == "memset" { 1 } else { 2 }) {
            let mut value = arg;
            // Discard only pointer-to-pointer casts in the same address
            // space. A void* cast of &p does not change the copied object.
            while let Expr::Cast(_, inner, _, _) = value {
                match (
                    checker.infer_expr_ctype(value),
                    checker.infer_expr_ctype(inner),
                ) {
                    (Some(CType::Pointer(_, a)), Some(CType::Pointer(_, b)))
                        if a.space == b.space =>
                    {
                        value = inner
                    }
                    _ => break,
                }
            }
            if let Some(CType::Pointer(element, _) | CType::Array(element, _)) =
                checker.infer_expr_ctype(value)
                && ctypes_compatible(&element, &size_ty)
            {
                return;
            }
        }
        let roles = if name == "memcmp" {
            [(0, "first source"), (1, "second source")]
        } else {
            [(0, "destination"), (1, "source")]
        };
        for (index, role) in roles {
            if index == 1 && name == "memset" {
                break;
            }
            let Some(CType::Pointer(element, quals)) = checker.infer_expr_ctype(&args[index])
            else {
                continue;
            };
            let arg_ty = CType::Pointer(element.clone(), quals);
            let same = matches!(&**size,SizeofArg::Expr(e) if same_expression(e,&args[index]));
            let string_op = matches!(name, "strncpy" | "strncat");
            let message = if same {
                let suggestion =
                    if !string_op && matches!(&**size, SizeofArg::Expr(Expr::AddressOf(..))) {
                        "remove the addressof"
                    } else if string_op || element.is_char_type() {
                        "provide an explicit length"
                    } else {
                        "dereference it"
                    };
                format!(
                    "argument to 'sizeof' in '{name}' call is the same expression as the {role}; did you mean to {suggestion}?"
                )
            } else if !string_op && arg_ty == size_ty && !matches!(*element, CType::Void) {
                // An unrelated void* sizeof expression carries no buffer
                // element type. GCC diagnoses identical expressions above,
                // but does not infer a mistake from void* type equality.
                format!(
                    "argument to 'sizeof' in '{name}' call is the same pointer type '{}' as the {role}; expected '{}' or an explicit length",
                    gcc_format_type_name(&arg_ty),
                    gcc_format_type_name(&element)
                )
            } else {
                continue;
            };
            self.report_source_warning(W::SizeofPointerMemaccess, message, args[2].span());
            break;
        }
    }
    pub(super) fn warn_nonnull_call(&self, callee: &Expr, args: &[Expr], span: Span) {
        if self.unevaluated_depth.get() != 0
            || self.div_zero_quiet.get() != 0
            || !self.warning_on(W::NonNull, span)
        {
            return;
        }
        let Some(ty) = self.expr_type_checker().infer_expr_ctype(callee) else {
            return;
        };
        let Some(ft) = ty.get_function_type() else {
            return;
        };
        let Some(contract) = &ft.diagnostics else {
            return;
        };
        for (index, (arg, (ty, _))) in args.iter().zip(&ft.params).enumerate() {
            if contract.marks_nonnull(index, ty) && self.null_for_contract(arg) {
                if self.report_source_warning(
                    W::NonNull,
                    format!("argument {} null where non-null expected", index + 1),
                    callee.span(),
                ) && let Expr::Identifier(name, _) = callee
                    && let Some((_, binding)) = self.symbol_table.diagnostic_binding(name)
                {
                    self.diagnostics.borrow_mut().note(
                        format!("in a call to function '{name}' declared 'nonnull'"),
                        binding.span,
                    );
                }
            }
        }
    }
    pub(super) fn null_for_contract(&self, expr: &Expr) -> bool {
        let mut root = expr;
        while let Expr::Cast(_, inner, _, _) = root {
            root = inner;
        }
        self.eval_const_expr(root) == Some(0)
    }
    pub(super) fn warn_nonnull_comparison(&self, expr: &Expr, span: Span) {
        if !self.warning_on(W::NonNullCompare, span) {
            return;
        }
        let Expr::Identifier(name, _) = expr else {
            return;
        };
        if self
            .symbol_table
            .diagnostic_binding(name)
            .is_some_and(|(_, b)| self.nonnull_parameter_spans.contains(&b.span))
        {
            self.report_source_warning(
                W::NonNullCompare,
                format!("'nonnull' argument '{name}' compared to NULL"),
                span,
            );
        }
    }
    pub(super) fn warn_member_use(&self, base: &Expr, name: &str, indirect: bool, span: Span) {
        let Some(mut ty) = self.expr_type_checker().infer_expr_ctype(base) else {
            return;
        };
        if indirect {
            if let CType::Pointer(inner, _) | CType::Array(inner, _) = ty {
                ty = *inner;
            } else {
                return;
            }
        }
        let (CType::Struct(key) | CType::Union(key)) = ty else {
            return;
        };
        let layouts = self.result.type_context.borrow_struct_layouts();
        let mut work = vec![key];
        while let Some(key) = work.pop() {
            let Some(layout) = layouts.get(key.as_ref()) else {
                continue;
            };
            for field in &layout.fields {
                if field.name == name {
                    self.diagnostics.borrow_mut().diagnose_attribute_use(
                        name,
                        &field.use_attrs,
                        span,
                        Some(field.declaration_span),
                    );
                    return;
                }
                if field.name.is_empty()
                    && let CType::Struct(key) | CType::Union(key) = &field.ty
                {
                    work.push(key.clone());
                }
            }
        }
    }
}
