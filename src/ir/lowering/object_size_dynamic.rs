//! Plan dynamic extent queries before emitting anything. An unknown operand
//! must not leave a speculative count load, pointer evaluation or partial CFG.

use super::lower::Lowerer;
use crate::common::types::{CType, IrType, target_ptr_size};
use crate::frontend::parser::ast::{BinOp, Expr};
use crate::ir::reexports::{IrBinOp, IrCmpOp, Operand, Value};

/// Only direct storage, cached VLA bounds and declared counted-by contracts
/// are sources. Arbitrary pointer initializers/loads are not flow analysis.
enum Source {
    Constant(usize),
    Cached(Value),
    Counted {
        count: Expr,
        ty: CType,
        stride: usize,
    },
}

enum Plan<'a> {
    Source(Source),
    Unknown,
    Offset {
        source: Source,
        base_offset: usize,
        index: &'a Expr,
        index_ty: CType,
        stride: usize,
        subtract: bool,
    },
    Choice {
        condition: &'a Expr,
        yes: Box<Plan<'a>>,
        no: Box<Plan<'a>>,
    },
}

impl Lowerer {
    pub(super) fn dynamic_object_extent(
        &mut self,
        arg: &Expr,
        mode: u8,
        unknown: Operand,
    ) -> Operand {
        let mut budget = 128;
        let plan = self
            .plan_object_extent(arg, mode, &mut budget)
            .unwrap_or(Plan::Unknown);
        self.emit_object_extent(&plan, unknown)
    }

    fn object_extent_source(
        &self,
        expr: &Expr,
        subobject: bool,
        depth: usize,
    ) -> Option<(Source, usize)> {
        let depth = depth.checked_sub(1)?;
        if let Some(selected) = self.object_query_selected(expr) {
            return self.object_extent_source(selected, subobject, depth);
        }
        if let Expr::Cast(_, inner, _, _) = expr
            && self.address_preserving_cast(expr, inner)
        {
            return self.object_extent_source(inner, subobject, depth);
        }
        // Keep a counted-by or cached-VLA source through a constant prefix.
        // Falling back to the enclosing static allocation here would ignore
        // a count that has changed since initialization.
        if let Expr::BinaryOp(op @ (BinOp::Add | BinOp::Sub), left, right, _) = expr {
            let (base, index) = if self.object_stride(left).is_some() {
                (left.as_ref(), self.object_index(right)?)
            } else if *op == BinOp::Add {
                (right.as_ref(), self.object_index(left)?)
            } else {
                return None;
            };
            let (source, offset) = self.object_extent_source(base, subobject, depth)?;
            let delta = index.checked_mul(self.object_stride(base)? as i128)?;
            let final_offset = if *op == BinOp::Sub {
                (offset as i128).checked_sub(delta)?
            } else {
                (offset as i128).checked_add(delta)?
            };
            return Some((source, usize::try_from(final_offset).ok()?));
        }
        // Cached allocation size is a value already computed at declaration;
        // neither sizeof's original expression nor its effects are replayed.
        let lvalue = if let Expr::AddressOf(inner, _) = expr {
            inner.as_ref()
        } else {
            expr
        };
        if let Expr::Identifier(name, _) = lvalue
            && let Some(local) = self.func_state.as_ref().and_then(|fs| fs.locals.get(name))
            && let Some(size) = local.vla_size
        {
            return Some((Source::Cached(size), 0));
        }
        if let Some((
            member,
            ty,
            CType::Array(element, None | Some(0)) | CType::Pointer(element, _),
        )) = self.resolve_counted_by_member_expr(lvalue)
        {
            let stride = self.complete_object_size(&element)?;
            let count = match lvalue {
                Expr::MemberAccess(base, _, span) => {
                    Expr::MemberAccess(base.clone(), member, *span)
                }
                Expr::PointerMemberAccess(base, _, span) => {
                    Expr::PointerMemberAccess(base.clone(), member, *span)
                }
                _ => return None,
            };
            return Some((Source::Counted { count, ty, stride }, 0));
        }
        let (size, offset) = self.resolve_ptr_object_and_offset(expr, subobject, depth)?;
        let offset = usize::try_from(offset).ok()?;
        (offset <= size).then_some((Source::Constant(size), offset))
    }

    fn plan_object_extent<'a>(
        &self,
        arg: &'a Expr,
        mode: u8,
        budget: &mut usize,
    ) -> Option<Plan<'a>> {
        *budget = budget.checked_sub(1)?;
        if let Some(selected) = self.object_query_selected(arg) {
            return self.plan_object_extent(selected, mode, budget);
        }
        if let Expr::Conditional(condition, yes, no, _) = arg {
            let yes = self
                .plan_object_extent(yes, mode, budget)
                .unwrap_or(Plan::Unknown);
            let no = self
                .plan_object_extent(no, mode, budget)
                .unwrap_or(Plan::Unknown);
            if matches!(yes, Plan::Unknown) && matches!(no, Plan::Unknown) {
                return None;
            }
            return Some(Plan::Choice {
                condition,
                yes: Box::new(yes),
                no: Box::new(no),
            });
        }
        if let Expr::Cast(_, inner, _, _) = arg
            && self.address_preserving_cast(arg, inner)
        {
            return self.plan_object_extent(inner, mode, budget);
        }
        if let Expr::AddressOf(inner, _) = arg
            && let Expr::Deref(pointer, _) = inner.as_ref()
        {
            return self.plan_object_extent(pointer, mode, budget);
        }
        // The address of an indexed element has the same displacement, but
        // modes 1/3 constrain a fixed row before applying its column index.
        let indexed = if let Expr::AddressOf(inner, _) = arg {
            inner.as_ref()
        } else {
            arg
        };
        let (left, right, subtract, subscript) = match indexed {
            Expr::BinaryOp(op @ (BinOp::Add | BinOp::Sub), left, right, _) => {
                (left.as_ref(), right.as_ref(), *op == BinOp::Sub, false)
            }
            Expr::ArraySubscript(left, right, _) => (left.as_ref(), right.as_ref(), false, true),
            _ => {
                if let Some((source @ (Source::Cached(_) | Source::Counted { .. }), 0)) =
                    self.object_extent_source(arg, mode & 1 != 0, 64)
                {
                    return Some(Plan::Source(source));
                }
                return self
                    .try_static_object_size(arg, mode & 1 != 0)
                    .map(|size| Plan::Source(Source::Constant(size)));
            }
        };
        let (base, index) = if self.object_stride(left).is_some() {
            (left, right)
        } else if !subtract {
            (right, left)
        } else {
            return None;
        };
        let stride = self.object_stride(base)?;
        let index_ty = self.get_expr_ctype(index)?;
        if !index_ty.is_integer() {
            return None;
        }
        let (source, base_offset) = if subscript
            && mode & 1 != 0
            && matches!(self.get_expr_ctype(base)?, CType::Array(_, Some(_)))
        {
            (
                Source::Constant(self.complete_object_size(&self.get_expr_ctype(base)?)?),
                0,
            )
        } else {
            self.object_extent_source(base, mode & 1 != 0, 64)?
        };
        if let Source::Constant(size) = &source
            && let Some(index) = self.object_index(index)
        {
            let delta = index.checked_mul(stride as i128)?;
            let offset = if subtract {
                (base_offset as i128).checked_sub(delta)?
            } else {
                (base_offset as i128).checked_add(delta)?
            };
            return Some(Plan::Source(Source::Constant(
                super::object_size::remaining_bytes(*size, offset),
            )));
        }
        // A wide runtime index must not be truncated into a fictitious
        // in-object displacement. The constant proof above retains all bits.
        if index_ty.size() > target_ptr_size() {
            return None;
        }
        Some(Plan::Offset {
            source,
            base_offset,
            index,
            index_ty,
            stride,
            subtract,
        })
    }

    fn emit_object_source(&mut self, source: &Source) -> Operand {
        let size_ty = Self::size_ir_type();
        match source {
            Source::Constant(size) => Self::uconst(size_ty, *size as u64),
            Source::Cached(value) => Operand::Value(*value),
            Source::Counted { count, ty, stride } => {
                let raw_ty = IrType::from_ctype(ty);
                let raw = self.lower_expr(count);
                let converted = Operand::Value(self.emit_cast_val(raw, raw_ty, size_ty));
                let count = if ty.is_unsigned() {
                    converted
                } else {
                    // Test negativity before narrowing: a signed wide count's
                    // sign is not the sign of its low pointer-sized limb.
                    let negative =
                        self.emit_cmp_val(IrCmpOp::Slt, raw, Self::uconst(raw_ty, 0), raw_ty);
                    Operand::Value(self.emit_select_val(
                        Operand::Value(negative),
                        Self::uconst(size_ty, 0),
                        converted,
                        size_ty,
                    ))
                };
                if *stride == 1 {
                    count
                } else {
                    Operand::Value(self.emit_binop_val(
                        IrBinOp::Mul,
                        count,
                        Self::uconst(size_ty, *stride as u64),
                        size_ty,
                    ))
                }
            }
        }
    }

    fn emit_extent_direction(
        &mut self,
        size: Operand,
        base_offset: usize,
        magnitude: Operand,
        stride: usize,
        backwards: bool,
    ) -> Operand {
        let ty = Self::size_ir_type();
        let base = Self::uconst(ty, base_offset as u64);
        let available = Operand::Value(self.emit_binop_val(IrBinOp::Sub, size, base, ty));
        if stride == 0 {
            let fits = self.emit_cmp_val(IrCmpOp::Ule, base, size, ty);
            return Operand::Value(self.emit_select_val(
                Operand::Value(fits),
                available,
                Self::uconst(ty, 0),
                ty,
            ));
        }
        let limit_bytes = if backwards { base } else { available };
        let limit = if stride == 1 {
            limit_bytes
        } else {
            Operand::Value(self.emit_binop_val(
                IrBinOp::UDiv,
                limit_bytes,
                Self::uconst(ty, stride as u64),
                ty,
            ))
        };
        let fits = self.emit_cmp_val(IrCmpOp::Ule, magnitude, limit, ty);
        let delta = if stride == 1 {
            magnitude
        } else {
            Operand::Value(self.emit_binop_val(
                IrBinOp::Mul,
                magnitude,
                Self::uconst(ty, stride as u64),
                ty,
            ))
        };
        // Unsigned arithmetic is defined even on a rejected path. The
        // quotient test proves accepted multiplication cannot overflow.
        // A dynamic count can be smaller than a constant prefix; check the
        // final offset as well, permitting a backwards index to recover it.
        let offset = Operand::Value(self.emit_binop_val(
            if backwards {
                IrBinOp::Sub
            } else {
                IrBinOp::Add
            },
            base,
            delta,
            ty,
        ));
        let in_range = self.emit_cmp_val(
            IrCmpOp::Ule,
            if backwards { offset } else { base },
            size,
            ty,
        );
        let fits = self.emit_binop_val(
            IrBinOp::And,
            Operand::Value(fits),
            Operand::Value(in_range),
            IrType::I32,
        );
        let result = self.emit_binop_val(IrBinOp::Sub, size, offset, ty);
        Operand::Value(self.emit_select_val(
            Operand::Value(fits),
            Operand::Value(result),
            Self::uconst(ty, 0),
            ty,
        ))
    }

    fn emit_object_extent(&mut self, plan: &Plan<'_>, unknown: Operand) -> Operand {
        let ty = Self::size_ir_type();
        match plan {
            Plan::Unknown => unknown,
            Plan::Source(source) => self.emit_object_source(source),
            Plan::Choice { condition, yes, no } => {
                // Do not speculate an unselected counted-by dereference or
                // index expression. Reuse ordinary typed conditional CFG/SSA
                // merging, including wide and floating condition truth.
                self.emit_ternary_branch_cond(
                    condition,
                    ty,
                    |this| this.emit_object_extent(yes, unknown),
                    |this| this.emit_object_extent(no, unknown),
                )
            }
            Plan::Offset {
                source,
                base_offset,
                index,
                index_ty,
                stride,
                subtract,
            } => {
                let size = self.emit_object_source(source);
                if *stride == 0 {
                    return self.emit_extent_direction(
                        size,
                        *base_offset,
                        Self::uconst(ty, 0),
                        0,
                        false,
                    );
                }
                let raw_ty = IrType::from_ctype(index_ty);
                let raw = self.lower_expr(index);
                let index = Operand::Value(self.emit_cast_val(raw, raw_ty, ty));
                let positive =
                    self.emit_extent_direction(size, *base_offset, index, *stride, *subtract);
                if index_ty.is_unsigned() {
                    return positive;
                }
                let negative =
                    self.emit_cmp_val(IrCmpOp::Slt, raw, Self::uconst(raw_ty, 0), raw_ty);
                let magnitude = self.emit_binop_val(IrBinOp::Sub, Self::uconst(ty, 0), index, ty);
                let backwards = self.emit_extent_direction(
                    size,
                    *base_offset,
                    Operand::Value(magnitude),
                    *stride,
                    !subtract,
                );
                Operand::Value(self.emit_select_val(
                    Operand::Value(negative),
                    backwards,
                    positive,
                    ty,
                ))
            }
        }
    }
}
