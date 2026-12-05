//! Object extents are provenance proofs, not `sizeof` of a pointer carrier.
//! Keep query-only pointer analysis independent of runtime pointer evaluation.

use super::lower::Lowerer;
use crate::common::types::{CType, IrType};
use crate::frontend::parser::ast::{BinOp, Expr};
use crate::ir::reexports::{IrBinOp, IrCmpOp, Operand};

impl Lowerer {
    pub(super) fn lower_object_size_builtin(
        &mut self,
        name: &str,
        args: &[Expr],
    ) -> Option<Operand> {
        let is_dynamic = name == "__builtin_dynamic_object_size";
        let obj_type = if args.len() >= 2 {
            self.eval_const_expr(&args[1])
                .and_then(|c| c.to_i64())
                .unwrap_or(0)
        } else {
            0
        };
        let sz_ty = Self::size_ir_type();
        let unknown_op = if obj_type == 2 || obj_type == 3 {
            Self::uconst(sz_ty, 0)
        } else {
            Self::uconst(sz_ty, u64::MAX)
        };

        let Some(arg0) = args.first() else {
            return Some(unknown_op);
        };

        if !is_dynamic && Self::expr_may_have_side_effects(arg0) {
            return Some(unknown_op);
        }

        if is_dynamic {
            if let Some(dyn_bytes) = self.try_lower_counted_by_object_size(arg0, sz_ty) {
                return Some(dyn_bytes);
            }
        }

        let subobj = (obj_type & 1) != 0;
        if let Some(known_sz) = self.try_static_object_size(arg0, subobj) {
            return Some(Self::uconst(sz_ty, known_sz as u64));
        }

        Some(unknown_op)
    }

    fn try_lower_counted_by_object_size(&mut self, arg0: &Expr, sz_ty: IrType) -> Option<Operand> {
        let (
            cnt_member,
            cnt_ct,
            CType::Array(elem_ct, None | Some(0)) | CType::Pointer(elem_ct, _),
        ) = self.resolve_counted_by_member_expr(arg0)?
        else {
            return None;
        };
        let elem_sz = elem_ct.size_ctx(&*self.types.borrow_struct_layouts());
        let cnt_expr = match arg0 {
            Expr::MemberAccess(base, _, span) => {
                Expr::MemberAccess(base.clone(), cnt_member, *span)
            }
            Expr::PointerMemberAccess(base, _, span) => {
                Expr::PointerMemberAccess(base.clone(), cnt_member, *span)
            }
            _ => return None,
        };
        if elem_sz == 0 {
            let _ = self.lower_expr(&cnt_expr);
            return Some(Self::uconst(sz_ty, 0));
        }
        let cnt_op = if cnt_ct.is_unsigned() {
            self.lower_expr_with_type(&cnt_expr, sz_ty)
        } else {
            let signed_sz_ty = if sz_ty == IrType::U64 {
                IrType::I64
            } else {
                IrType::I32
            };
            let raw_cnt = self.lower_expr_with_type(&cnt_expr, signed_sz_ty);
            let neg = self.emit_cmp_val(
                IrCmpOp::Slt,
                raw_cnt,
                Self::uconst(signed_sz_ty, 0),
                signed_sz_ty,
            );
            let clamped = self.emit_select_val(
                Operand::Value(neg),
                Self::uconst(signed_sz_ty, 0),
                raw_cnt,
                signed_sz_ty,
            );
            Operand::Value(self.emit_cast_val(Operand::Value(clamped), signed_sz_ty, sz_ty))
        };
        let bytes = if elem_sz == 1 {
            cnt_op
        } else if elem_sz.is_power_of_two() {
            let sh = elem_sz.trailing_zeros() as u64;
            Operand::Value(self.emit_binop_val(
                IrBinOp::Shl,
                cnt_op,
                Self::uconst(sz_ty, sh),
                sz_ty,
            ))
        } else {
            Operand::Value(self.emit_binop_val(
                IrBinOp::Mul,
                cnt_op,
                Self::uconst(sz_ty, elem_sz as u64),
                sz_ty,
            ))
        };
        Some(bytes)
    }

    pub(super) fn try_static_object_size(&self, arg: &Expr, subobj: bool) -> Option<usize> {
        if Self::expr_may_have_side_effects(arg) {
            return None;
        }
        let (size, offset) = self.resolve_ptr_object_and_offset(arg, subobj, 64)?;
        Some(remaining_bytes(size, offset))
    }

    // CType::Array(_, None) has a pointer-sized recovery layout, NOT an
    // object extent. Genuine zero-length complete arrays remain size zero.
    fn complete_object_size(&self, ty: &CType) -> Option<usize> {
        match ty {
            CType::Array(_, None) | CType::Void | CType::Function(_) => None,
            CType::Array(element, Some(count)) => {
                self.complete_object_size(element)?.checked_mul(*count)
            }
            _ => Some(ty.size_ctx(&*self.types.borrow_struct_layouts())),
        }
    }

    fn named_object_size(&self, name: &str, expr: &Expr) -> Option<usize> {
        if let Some(local) = self.func_state.as_ref().and_then(|fs| fs.locals.get(name)) {
            if local.vla_size.is_some() {
                return None;
            }
            // Static flexible-array initializers can allocate more storage
            // than sizeof(the declared record). Prefer the emitted object.
            if let Some(global) = &local.static_global_name {
                return self
                    .module
                    .globals
                    .iter()
                    .find(|g| &g.name == global)
                    .map(|g| g.size);
            }
            return self.complete_object_size(&self.get_expr_ctype(expr)?);
        }
        let ty = self.get_expr_ctype(expr)?;
        if matches!(ty, CType::Struct(_) | CType::Union(_)) {
            let symbol = self.asm_label_map.get(name).map_or(name, String::as_str);
            if let Some(global) = self
                .module
                .globals
                .iter()
                .find(|g| g.name == symbol && !g.is_extern)
            {
                return Some(global.size);
            }
            // A not-yet-emitted record may acquire a flexible-array image.
            let key = match &ty {
                CType::Struct(k) | CType::Union(k) => k,
                _ => unreachable!(),
            };
            let layouts = self.types.borrow_struct_layouts();
            if layouts
                .get(key.as_ref())?
                .fields
                .iter()
                .any(|f| matches!(f.ty, CType::Array(_, None)))
            {
                return None;
            }
        }
        self.complete_object_size(&ty)
    }

    fn address_preserving_cast(&self, outer: &Expr, inner: &Expr) -> bool {
        let Some(from) = self.get_expr_ctype(inner).map(|t| t.decayed_value_ctype()) else {
            return false;
        };
        let Some(to) = self.get_expr_ctype(outer).map(|t| t.decayed_value_ctype()) else {
            return false;
        };
        let address_bits = |ty: &CType| {
            matches!(ty, CType::Pointer(..))
                || (ty.is_integer() && ty.size() >= crate::common::types::target_ptr_size())
        };
        if !address_bits(&from) || !address_bits(&to) {
            return false;
        }
        match (&from, &to) {
            (CType::Pointer(_, a), CType::Pointer(_, b)) => a.space == b.space,
            (CType::Pointer(_, a), _) | (_, CType::Pointer(_, a)) => {
                a.space == crate::common::types::AddressSpace::Default
            }
            _ => true,
        }
    }

    fn object_index(&self, expr: &Expr) -> Option<i128> {
        let ty = self.get_expr_ctype(expr)?;
        if !ty.is_integer() {
            return None;
        }
        let value = self.eval_const_expr(expr)?.to_i128()?;
        if ty.is_unsigned() {
            if ty.size() == 16 {
                return i128::try_from(value as u128).ok();
            }
            return Some(value & ((1i128 << (ty.size() * 8)) - 1));
        }
        Some(value)
    }

    fn object_stride(&self, expr: &Expr) -> Option<usize> {
        match self.get_expr_ctype(expr)? {
            CType::Pointer(element, _) | CType::Array(element, _) => {
                if matches!(element.as_ref(), CType::Void) {
                    Some(1)
                } else {
                    self.complete_object_size(&element)
                }
            }
            _ => None,
        }
    }

    /// Resolve a pointer to its proven object and signed byte displacement.
    /// The depth budget is a refusal boundary, never an invented size.
    fn resolve_ptr_object_and_offset(
        &self,
        expr: &Expr,
        subobj: bool,
        depth: usize,
    ) -> Option<(usize, i128)> {
        let depth = depth.checked_sub(1)?;
        match expr {
            Expr::StringLiteral(s, _) => Some((s.len().checked_add(1)?, 0)),
            Expr::WideStringLiteral(s, _) => {
                Some((s.chars().count().checked_add(1)?.checked_mul(4)?, 0))
            }
            Expr::Char16StringLiteral(s, _) => {
                Some((s.encode_utf16().count().checked_add(1)?.checked_mul(2)?, 0))
            }
            Expr::Cast(_, inner, _, _) if self.address_preserving_cast(expr, inner) => {
                self.resolve_ptr_object_and_offset(inner, subobj, depth)
            }
            Expr::AddressOf(inner, _) => {
                self.resolve_lvalue_object_and_offset(inner, subobj, depth)
            }
            Expr::Identifier(..)
            | Expr::MemberAccess(..)
            | Expr::PointerMemberAccess(..)
            | Expr::ArraySubscript(..)
                if matches!(self.get_expr_ctype(expr)?, CType::Array(..)) =>
            {
                self.resolve_lvalue_object_and_offset(expr, subobj, depth)
            }
            Expr::BinaryOp(op @ (BinOp::Add | BinOp::Sub), lhs, rhs, _) => {
                let (base, index) = if let Some(index) = self.object_index(rhs) {
                    (
                        lhs.as_ref(),
                        if *op == BinOp::Sub {
                            index.checked_neg()?
                        } else {
                            index
                        },
                    )
                } else if *op == BinOp::Add {
                    (rhs.as_ref(), self.object_index(lhs)?)
                } else {
                    return None;
                };
                let stride = self.object_stride(base)? as i128;
                let (size, offset) = self.resolve_ptr_object_and_offset(base, subobj, depth)?;
                Some((size, offset.checked_add(index.checked_mul(stride)?)?))
            }
            Expr::Conditional(cond, yes, no, _) => {
                let value = self.eval_const_expr(cond)?;
                let truth = crate::common::const_eval::const_truth(
                    &value,
                    self.get_expr_ctype(cond).as_ref(),
                );
                self.resolve_ptr_object_and_offset(if truth { yes } else { no }, subobj, depth)
            }
            _ => None,
        }
    }

    fn member_object_and_offset(
        &self,
        base: &Expr,
        field: &str,
        indirect: bool,
        subobj: bool,
        depth: usize,
    ) -> Option<(usize, i128)> {
        let base_ty = self.get_expr_ctype(base)?;
        let record = if indirect {
            match &base_ty {
                CType::Pointer(record, _) => record.as_ref(),
                _ => return None,
            }
        } else {
            &base_ty
        };
        let key = match record {
            CType::Struct(k) | CType::Union(k) => k,
            _ => return None,
        };
        let (offset, ty) = {
            let layouts = self.types.borrow_struct_layouts();
            layouts.get(key.as_ref())?.field_offset(field, &*layouts)?
        };
        if subobj && let Some(size) = self.complete_object_size(&ty) {
            return Some((size, 0));
        }
        // An incomplete member can only use actual enclosing storage. An
        // arbitrary pointer to a record is not evidence of its flexible tail.
        let (size, base_offset) = if indirect {
            self.resolve_ptr_object_and_offset(base, false, depth)?
        } else {
            self.resolve_lvalue_object_and_offset(base, false, depth)?
        };
        Some((size, base_offset.checked_add(offset as i128)?))
    }

    fn resolve_lvalue_object_and_offset(
        &self,
        expr: &Expr,
        subobj: bool,
        depth: usize,
    ) -> Option<(usize, i128)> {
        let depth = depth.checked_sub(1)?;
        match expr {
            Expr::Identifier(name, _) => Some((self.named_object_size(name, expr)?, 0)),
            Expr::Deref(inner, _) => self.resolve_ptr_object_and_offset(inner, subobj, depth),
            Expr::MemberAccess(base, field, _) => {
                self.member_object_and_offset(base, field, false, subobj, depth)
            }
            Expr::PointerMemberAccess(base, field, _) => {
                self.member_object_and_offset(base, field, true, subobj, depth)
            }
            Expr::ArraySubscript(base, idx, _) => {
                let (base, idx) = if self.object_stride(base).is_some() {
                    (base, idx)
                } else {
                    (idx, base)
                };
                let index = self.object_index(idx)?;
                let stride = self.object_stride(base)?;
                let (size, offset) =
                    if subobj && matches!(self.get_expr_ctype(base)?, CType::Array(..)) {
                        // &matrix[row][column] is bounded by its row for modes
                        // 1/3; decay of matrix[row] still uses its enclosing array.
                        (self.complete_object_size(&self.get_expr_ctype(base)?)?, 0)
                    } else {
                        self.resolve_ptr_object_and_offset(base, subobj, depth)?
                    };
                Some((
                    size,
                    offset.checked_add(index.checked_mul(stride as i128)?)?,
                ))
            }
            _ => None,
        }
    }
}

fn remaining_bytes(size: usize, offset: i128) -> usize {
    usize::try_from(offset)
        .ok()
        .map_or(0, |offset| size.saturating_sub(offset))
}

#[cfg(test)]
mod tests {
    use super::remaining_bytes;

    #[test]
    fn known_extents_saturate_without_unsigned_wrap() {
        for size in [0, 1, 7, 24, 4096, usize::MAX] {
            assert_eq!(remaining_bytes(size, 0), size);
            assert_eq!(remaining_bytes(size, size as i128), 0);
            assert_eq!(remaining_bytes(size, -1), 0);
            assert_eq!(remaining_bytes(size, i128::MIN), 0);
            assert_eq!(remaining_bytes(size, i128::MAX), 0);
            if size != 0 {
                assert_eq!(remaining_bytes(size, 1), size - 1);
            }
        }
    }
}
