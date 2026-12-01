//! Expression operator lowering: binary ops, unary ops, conditional/ternary,
//! short-circuit logical operators, and increment/decrement.
//!
//! Extracted from expr.rs to keep expression lowering manageable.

use super::lower::Lowerer;
use crate::common::const_eval as shared_const_eval;
use crate::common::types::{AddressSpace, CType, IrType, widened_op_type};
use crate::frontend::parser::ast::{BinOp, Expr, PostfixOp, UnaryOp};
use crate::ir::reexports::{
    AtomicRmwOp, Instruction, IrBinOp, IrCmpOp, IrConst, IrUnaryOp, Operand, Terminator, Value,
};

impl Lowerer {
    // -----------------------------------------------------------------------
    // Binary operations
    // -----------------------------------------------------------------------

    pub(super) fn lower_binary_op(&mut self, op: &BinOp, lhs: &Expr, rhs: &Expr) -> Operand {
        match op {
            BinOp::LogicalAnd => return self.lower_short_circuit(lhs, rhs, true),
            BinOp::LogicalOr => return self.lower_short_circuit(lhs, rhs, false),
            _ => {}
        }

        // Vector arithmetic (element-wise) -- check before constant folding since
        // vectors can't be constant-folded and get_expr_type doesn't handle them.
        // Per GCC vector extensions, if either operand is a vector, the operation
        // is element-wise. A scalar operand is splatted (broadcast) to all lanes.
        if matches!(
            op,
            BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Mod
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Shl
                | BinOp::Shr
        ) {
            let lhs_ct = self.expr_ctype(lhs);
            if lhs_ct.is_vector() {
                return self.lower_vector_binary_op(op, lhs, rhs, &lhs_ct);
            }
            let rhs_ct = self.expr_ctype(rhs);
            if rhs_ct.is_vector() {
                return self.lower_vector_binary_op(op, lhs, rhs, &rhs_ct);
            }
        }

        // Vector comparisons (==, !=, <, <=, >, >=).  These must be lowered
        // element-wise here; the scalar/pointer fall-through below would
        // otherwise compare a vector's stack address against the scalar
        // operand (miscompiling PR 110817 and friends).  Float lanes take it
        // too: `Cmp` on F32/F64 is the same ordered compare scalar `<` uses,
        // and the fall-through compared the vector's stack address against
        // the other operand, so `(f < g)[i]` dereferenced a 0/1 boolean.
        if matches!(
            op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        ) {
            for side in [lhs, rhs] {
                let ct = self.expr_ctype(side);
                if ct
                    .vector_info()
                    .is_some_and(|(elem, _)| Self::vector_cmp_lane_supported(elem))
                {
                    return self.lower_vector_cmp(*op, lhs, rhs, &ct);
                }
            }
        }

        // C23 decimal floating point: decimal operands never reach the
        // generic integer/float paths — all arithmetic and comparisons go
        // through the libbid (__bid_*) helper family (GCC-compatible).
        {
            let lhs_dec = self.expr_ctype(lhs).is_decimal();
            let rhs_dec = self.expr_ctype(rhs).is_decimal();
            if lhs_dec || rhs_dec {
                return self.lower_decimal_binop(op, lhs, rhs);
            }
        }

        // _Float128 constant arithmetic and comparisons fold exactly: the
        // binary128 soft-float helpers round like libgcc's __addtf3, __lttf2
        // & co. in round-to-nearest, so a constant operation need not become
        // a library call. An observable floating-point environment keeps it
        // at run time (the rounding mode or exception flags may differ).
        if matches!(
            op,
            BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Eq
                | BinOp::Ne
                | BinOp::Lt
                | BinOp::Le
                | BinOp::Gt
                | BinOp::Ge
        ) && !self.pass_policy.fp_environment_observable
        {
            let (lct, rct) = (self.expr_ctype(lhs), self.expr_ctype(rhs));
            let real = |ct: &CType| ct.is_arithmetic() && !ct.is_complex();
            if (lct == CType::Float128 || rct == CType::Float128) && real(&lct) && real(&rct) {
                if let Some(v) = self
                    .eval_const_expr(lhs)
                    .zip(self.eval_const_expr(rhs))
                    .and_then(|(l, r)| {
                        let a = shared_const_eval::f128_bytes_of(&l, Some(&lct))?;
                        let b = shared_const_eval::f128_bytes_of(&r, Some(&rct))?;
                        shared_const_eval::fold_f128_binop(op, &a, &b)
                    })
                {
                    return Operand::Const(v);
                }
            }
            if (lct.is_half_float() || rct.is_half_float())
                && lct != CType::Float128
                && rct != CType::Float128
                && real(&lct)
                && real(&rct)
                && !lct.is_decimal()
                && !rct.is_decimal()
            {
                if let Some(v) = self
                    .eval_const_expr(lhs)
                    .zip(self.eval_const_expr(rhs))
                    .and_then(|(l, r)| {
                        shared_const_eval::fold_half_binop(op, &l, Some(&lct), &r, Some(&rct))
                    })
                {
                    return Operand::Const(v);
                }
            }
        }

        // Fast path: constant-fold pure integer arithmetic at lowering time.
        // This ensures correct C type semantics (e.g., 32-bit int width for
        // expressions like (1 << 31) / N) which the IR-level fold pass may lose
        // since it operates on 64-bit values without C type information.
        // Only apply to integer-only operations (shifts, bitwise, int arithmetic).
        // Skip float-involving expressions since eval_const_binop_float doesn't
        // correctly handle mixed int/float type promotion (e.g., int - float).
        if matches!(
            op,
            BinOp::Shl
                | BinOp::Shr
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Mod
        ) {
            let lhs_ty = self.get_expr_type(lhs);
            let rhs_ty = self.get_expr_type(rhs);
            // _Float128 (carrier U128) is NOT an integer: folding its bit
            // pattern as an i128 would compute garbage (e.g. 1.5F128 * 3.125F128
            // multiplied as integers). F128 ops go through libgcc soft-float.
            let lhs_no_fold = self.expr_ctype(lhs).is_soft_float();
            let rhs_no_fold = self.expr_ctype(rhs).is_soft_float();
            let trapv_active = (self.signed_overflow_traps()
                && matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
                ))
                || (self.ubsan_active(super::ubsan::UbsanFlags::INT_DIV_ZERO)
                    && matches!(op, BinOp::Div | BinOp::Mod))
                || ((self.ubsan_active(super::ubsan::UbsanFlags::SHIFT_EXPONENT)
                    || self.ubsan_active(super::ubsan::UbsanFlags::SHIFT_BASE))
                    && matches!(op, BinOp::Shl | BinOp::Shr));
            if !trapv_active
                && !lhs_ty.is_float()
                && !rhs_ty.is_float()
                && !lhs_no_fold
                && !rhs_no_fold
            {
                if let Some(val) = self.eval_const_expr_from_parts(op, lhs, rhs) {
                    return Operand::Const(val);
                }
            }
        }

        // Complex arithmetic
        if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
            let lhs_ct = self.expr_ctype(lhs);
            let rhs_ct = self.expr_ctype(rhs);
            if lhs_ct.is_complex() || rhs_ct.is_complex() {
                return self.lower_complex_binary_op(op, lhs, rhs, &lhs_ct, &rhs_ct);
            }
        }

        // Pointer arithmetic
        if matches!(op, BinOp::Add | BinOp::Sub) {
            if let Some(result) = self.try_lower_pointer_arithmetic(op, lhs, rhs) {
                return result;
            }
        }

        // Complex equality/inequality
        if matches!(op, BinOp::Eq | BinOp::Ne) {
            let lhs_ct = self.expr_ctype(lhs);
            let rhs_ct = self.expr_ctype(rhs);
            if lhs_ct.is_complex() || rhs_ct.is_complex() {
                return self.lower_complex_comparison(op, lhs, rhs, &lhs_ct, &rhs_ct);
            }
        }

        // Pointer comparison
        if matches!(
            op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        ) && (self.expr_is_pointer(lhs) || self.expr_is_pointer(rhs))
        {
            let lhs_val = self.lower_expr(lhs);
            let rhs_val = self.lower_expr(rhs);
            let cmp_op = Self::binop_to_cmp(*op, true);
            let ptr_ty = crate::common::types::target_int_ir_type();
            let dest = self.emit_cmp_val(cmp_op, lhs_val, rhs_val, ptr_ty);
            return Operand::Value(dest);
        }

        // _Float128 (binary128): arithmetic and comparisons lower to libgcc
        // soft-float helper calls (__addtf3/__eqtf2/...), matching GCC.
        let lhs_ct = self.expr_ctype(lhs);
        let rhs_ct = self.expr_ctype(rhs);
        if matches!(lhs_ct, CType::Float128) || matches!(rhs_ct, CType::Float128) {
            return self.lower_f128_binop(op, lhs, lhs_ct, rhs, rhs_ct);
        }
        if (lhs_ct.is_half_float() || rhs_ct.is_half_float())
            && !lhs_ct.is_decimal()
            && !rhs_ct.is_decimal()
        {
            return self.lower_half_binop(op, lhs, &lhs_ct, rhs, &rhs_ct);
        }

        let result = self.lower_arithmetic_binop(op, lhs, rhs);
        if matches!(
            op,
            BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Shl
                | BinOp::Shr
        ) {
            let lhs_bf = self.direct_bitfield_type(lhs);
            let rhs_bf = self.direct_bitfield_type(rhs);
            if lhs_bf.is_some() || rhs_bf.is_some() {
                let (storage_ty, width) = match (lhs_bf, rhs_bf) {
                    (Some((lt, lw)), Some((rt, rw))) => {
                        (if lt.size() >= rt.size() { lt } else { rt }, lw.max(rw))
                    }
                    (Some(info), None) | (None, Some(info)) => info,
                    (None, None) => unreachable!(),
                };
                // Standard-width fields first undergo integer promotion; only
                // GCC's extended fields wider than unsigned int retain their
                // declared precision (e.g. a 40-bit shift/multiply wraps at
                // bit 40). Reapply precision only for that extension class.
                if width > 32 {
                    return self.truncate_to_bitfield_value(
                        result,
                        storage_ty,
                        width,
                        storage_ty.is_signed(),
                    );
                }
            }
        }
        result
    }

    fn direct_bitfield_type(&self, expr: &Expr) -> Option<(IrType, u32)> {
        match expr {
            Expr::MemberAccess(base, field, _) => {
                let (_, ty, info) = self.resolve_member_access_full(base, field);
                info.map(|(_, width)| (ty, width))
            }
            Expr::PointerMemberAccess(base, field, _) => {
                let (_, ty, info) = self.resolve_pointer_member_access_full(base, field);
                info.map(|(_, width)| (ty, width))
            }
            _ => None,
        }
    }

    /// Lower arithmetic/comparison on _Float128 via libgcc soft-float calls.
    fn lower_f128_binop(
        &mut self,
        op: &BinOp,
        lhs: &Expr,
        lhs_ct: CType,
        rhs: &Expr,
        rhs_ct: CType,
    ) -> Operand {
        let lhs_val = self.lower_expr(lhs);
        let rhs_val = self.lower_expr(rhs);
        let lhs128 = self.convert_to_f128(lhs_val, &lhs_ct);
        let rhs128 = self.convert_to_f128(rhs_val, &rhs_ct);
        match op {
            BinOp::Add => {
                let d = self.emit_f128_binop_call("__addtf3", lhs128, rhs128);
                Operand::Value(d)
            }
            BinOp::Sub => {
                let d = self.emit_f128_binop_call("__subtf3", lhs128, rhs128);
                Operand::Value(d)
            }
            BinOp::Mul => {
                let d = self.emit_f128_binop_call("__multf3", lhs128, rhs128);
                Operand::Value(d)
            }
            BinOp::Div => {
                let d = self.emit_f128_binop_call("__divtf3", lhs128, rhs128);
                Operand::Value(d)
            }
            BinOp::Eq => {
                let d = self.emit_f128_cmp_call("__eqtf2", lhs128, rhs128);
                let z = self.emit_cmp_val(
                    IrCmpOp::Eq,
                    Operand::Value(d),
                    Operand::Const(IrConst::I64(0)),
                    IrType::I32,
                );
                Operand::Value(z)
            }
            BinOp::Ne => {
                let d = self.emit_f128_cmp_call("__netf2", lhs128, rhs128);
                let z = self.emit_cmp_val(
                    IrCmpOp::Ne,
                    Operand::Value(d),
                    Operand::Const(IrConst::I64(0)),
                    IrType::I32,
                );
                Operand::Value(z)
            }
            BinOp::Lt => {
                let d = self.emit_f128_cmp_call("__lttf2", lhs128, rhs128);
                let z = self.emit_cmp_val(
                    IrCmpOp::Slt,
                    Operand::Value(d),
                    Operand::Const(IrConst::I64(0)),
                    IrType::I32,
                );
                Operand::Value(z)
            }
            BinOp::Le => {
                let d = self.emit_f128_cmp_call("__letf2", lhs128, rhs128);
                let z = self.emit_cmp_val(
                    IrCmpOp::Sle,
                    Operand::Value(d),
                    Operand::Const(IrConst::I64(0)),
                    IrType::I32,
                );
                Operand::Value(z)
            }
            BinOp::Gt => {
                let d = self.emit_f128_cmp_call("__gttf2", lhs128, rhs128);
                let z = self.emit_cmp_val(
                    IrCmpOp::Sgt,
                    Operand::Value(d),
                    Operand::Const(IrConst::I64(0)),
                    IrType::I32,
                );
                Operand::Value(z)
            }
            BinOp::Ge => {
                let d = self.emit_f128_cmp_call("__getf2", lhs128, rhs128);
                let z = self.emit_cmp_val(
                    IrCmpOp::Sge,
                    Operand::Value(d),
                    Operand::Const(IrConst::I64(0)),
                    IrType::I32,
                );
                Operand::Value(z)
            }
            _ => self.lower_arithmetic_binop(op, lhs, rhs),
        }
    }

    fn lower_complex_binary_op(
        &mut self,
        op: &BinOp,
        lhs: &Expr,
        rhs: &Expr,
        lhs_ct: &CType,
        rhs_ct: &CType,
    ) -> Operand {
        let result_ct = self.common_complex_type(lhs_ct, rhs_ct);

        // Special case: real - complex uses negation for imag part to preserve -0.0
        if *op == BinOp::Sub && !lhs_ct.is_complex() && rhs_ct.is_complex() {
            let lhs_val = self.lower_expr(lhs);
            let rhs_val = self.lower_expr(rhs);
            let rhs_complex = self.convert_to_complex(rhs_val, rhs_ct, &result_ct);
            let rhs_ptr = self.operand_to_value(rhs_complex);
            return self.lower_real_minus_complex(lhs_val, lhs_ct, rhs_ptr, &result_ct);
        }

        let lhs_val = self.lower_expr(lhs);
        let rhs_val = self.lower_expr(rhs);
        let lhs_complex = self.convert_to_complex(lhs_val, lhs_ct, &result_ct);
        let rhs_complex = self.convert_to_complex(rhs_val, rhs_ct, &result_ct);
        let lhs_ptr = self.operand_to_value(lhs_complex);
        let rhs_ptr = self.operand_to_value(rhs_complex);

        match op {
            BinOp::Add => self.lower_complex_add(lhs_ptr, rhs_ptr, &result_ct),
            BinOp::Sub => self.lower_complex_sub(lhs_ptr, rhs_ptr, &result_ct),
            BinOp::Mul => self.lower_complex_mul(lhs_ptr, rhs_ptr, &result_ct),
            BinOp::Div => self.lower_complex_div(lhs_ptr, rhs_ptr, &result_ct),
            _ => unreachable!("unsupported complex binary op: {:?}", op),
        }
    }

    fn try_lower_pointer_arithmetic(
        &mut self,
        op: &BinOp,
        lhs: &Expr,
        rhs: &Expr,
    ) -> Option<Operand> {
        let lhs_is_ptr = self.expr_is_pointer(lhs);
        let rhs_is_ptr = self.expr_is_pointer(rhs);
        // Use target-appropriate pointer-width type: I32 on ILP32, I64 on LP64
        let ptr_int_ty = crate::common::types::target_int_ir_type();

        if lhs_is_ptr && !rhs_is_ptr {
            let vla_stride = self.get_vla_stride_for_subscript(lhs);
            let elem_size = self.get_pointer_elem_size_from_expr(lhs);
            let rhs_ty = self.value_ir_type(rhs);
            let lhs_val = self.lower_expr(lhs);
            let rhs_val = self.lower_expr(rhs);
            // Widen the integer index to pointer width (sign-extend for signed types,
            // zero-extend for unsigned) before scaling and adding to the pointer.
            let rhs_val = self.emit_implicit_cast(rhs_val, rhs_ty, ptr_int_ty);
            let scaled_rhs = if let Some(stride_val) = vla_stride {
                let mul = self.emit_binop_val(
                    IrBinOp::Mul,
                    rhs_val,
                    Operand::Value(stride_val),
                    ptr_int_ty,
                );
                Operand::Value(mul)
            } else {
                self.scale_index(rhs_val, elem_size)
            };
            let ir_op = if *op == BinOp::Add {
                IrBinOp::Add
            } else {
                IrBinOp::Sub
            };
            let dest = self.emit_binop_val(ir_op, lhs_val, scaled_rhs, ptr_int_ty);
            Some(Operand::Value(dest))
        } else if rhs_is_ptr && !lhs_is_ptr && *op == BinOp::Add {
            let vla_stride = self.get_vla_stride_for_subscript(rhs);
            let elem_size = self.get_pointer_elem_size_from_expr(rhs);
            let lhs_ty = self.value_ir_type(lhs);
            let lhs_val = self.lower_expr(lhs);
            // Widen the integer index to pointer width before scaling and adding to the pointer.
            let lhs_val = self.emit_implicit_cast(lhs_val, lhs_ty, ptr_int_ty);
            let rhs_val = self.lower_expr(rhs);
            let scaled_lhs = if let Some(stride_val) = vla_stride {
                let mul = self.emit_binop_val(
                    IrBinOp::Mul,
                    lhs_val,
                    Operand::Value(stride_val),
                    ptr_int_ty,
                );
                Operand::Value(mul)
            } else {
                self.scale_index(lhs_val, elem_size)
            };
            let dest = self.emit_binop_val(IrBinOp::Add, scaled_lhs, rhs_val, ptr_int_ty);
            Some(Operand::Value(dest))
        } else if lhs_is_ptr && rhs_is_ptr && *op == BinOp::Sub {
            let vla_stride = self.get_vla_stride_for_subscript(lhs);
            let elem_size = self.get_pointer_elem_size_from_expr(lhs);
            let lhs_val = self.lower_expr(lhs);
            let rhs_val = self.lower_expr(rhs);
            let diff = self.emit_binop_val(IrBinOp::Sub, lhs_val, rhs_val, ptr_int_ty);
            if let Some(stride_val) = vla_stride {
                let scale = Operand::Value(stride_val);
                let dest =
                    self.emit_binop_val(IrBinOp::SDiv, Operand::Value(diff), scale, ptr_int_ty);
                Some(Operand::Value(dest))
            } else if elem_size > 1 {
                let scale = Operand::Const(IrConst::ptr_int(elem_size as i64));
                let dest =
                    self.emit_binop_val(IrBinOp::SDiv, Operand::Value(diff), scale, ptr_int_ty);
                Some(Operand::Value(dest))
            } else {
                Some(Operand::Value(diff))
            }
        } else {
            None
        }
    }

    /// Multiply an index value by a scale factor (for pointer arithmetic).
    pub(super) fn scale_index(&mut self, index: Operand, scale: usize) -> Operand {
        if scale <= 1 {
            return index;
        }
        let ptr_int_ty = crate::common::types::target_int_ir_type();
        let scaled = self.emit_binop_val(
            IrBinOp::Mul,
            index,
            Operand::Const(IrConst::ptr_int(scale as i64)),
            ptr_int_ty,
        );
        Operand::Value(scaled)
    }

    /// `lhs OP rhs` or `lhs OP= rhs` where OP takes integers only and an
    /// operand is floating: GCC's diagnostic, and a zero for the value.
    ///
    /// `%`, the shifts and the bitwise operators have integer operands (C11
    /// 6.5.5p2, 6.5.7p2, 6.5.10-12): there is no floating form to lower to,
    /// and the code generator has none to emit. The analyzer refuses a
    /// floating operand wherever it knows the operand types. Lowering knows
    /// all of them (the result of a builtin the analyzer has no type for),
    /// so this is the last place that can answer with the diagnostic where
    /// the code generator stopped with an internal error ("unsupported
    /// float binop: And on type F64").
    ///
    /// The place is the operator, where GCC points. The operands are still
    /// lowered, for what else is wrong in them.
    pub(super) fn reject_floating_operand_of_integer_operator(
        &mut self,
        op: &BinOp,
        lhs: &Expr,
        rhs: &Expr,
        lhs_ty: IrType,
        rhs_ty: IrType,
    ) -> Option<Operand> {
        if !crate::frontend::sema::integer_operands_only(*op)
            || !(lhs_ty.is_float() || rhs_ty.is_float())
        {
            return None;
        }
        let message = crate::frontend::sema::invalid_binary_operands(
            *op,
            &self.diagnosed_operand_ctype(lhs, lhs_ty),
            &self.diagnosed_operand_ctype(rhs, rhs_ty),
        );
        let place = self
            .binary_operator_span
            .take()
            .unwrap_or_else(|| lhs.span());
        self.emit_error(message, place);
        let _ = self.lower_expr(lhs);
        let _ = self.lower_expr(rhs);
        Some(Operand::Const(IrConst::I32(0)))
    }

    /// The C type an operand is named by in a diagnostic of the lowering:
    /// its C type, unless that is of another kind than the value it is
    /// lowered to. They are for the builtins whose C type nothing records:
    /// `__builtin_cbrtl(x)` is an `int` to `expr_ctype` and a `long double`
    /// to the lowering, and "invalid operands (have 'int' and 'int')" names
    /// no violation. (The width is the C type's to say: a literal `1` is an
    /// `int` lowered at register width.)
    fn diagnosed_operand_ctype(&self, expr: &Expr, lowered: IrType) -> CType {
        let ctype = self.expr_ctype(expr);
        match lowered {
            IrType::F32 if !ctype.is_floating() => CType::Float,
            IrType::F64 if !ctype.is_floating() => CType::Double,
            IrType::F128 if !ctype.is_floating() => CType::LongDouble,
            _ => ctype,
        }
    }

    pub(super) fn lower_arithmetic_binop(&mut self, op: &BinOp, lhs: &Expr, rhs: &Expr) -> Operand {
        let lhs_ty = self.infer_expr_type(lhs);
        let rhs_ty = self.infer_expr_type(rhs);
        let lhs_expr_ty = self.get_expr_type(lhs);
        let rhs_expr_ty = self.get_expr_type(rhs);

        if let Some(rejected) =
            self.reject_floating_operand_of_integer_operator(op, lhs, rhs, lhs_expr_ty, rhs_expr_ty)
        {
            return rejected;
        }

        let is_shift = matches!(op, BinOp::Shl | BinOp::Shr);

        let (op_ty, is_unsigned, common_ty) = if lhs_expr_ty.is_float() || rhs_expr_ty.is_float() {
            let ft = if lhs_expr_ty == IrType::F128 || rhs_expr_ty == IrType::F128 {
                IrType::F128
            } else if lhs_expr_ty == IrType::F64 || rhs_expr_ty == IrType::F64 {
                IrType::F64
            } else {
                IrType::F32
            };
            (ft, false, ft)
        } else if is_shift {
            let promoted_lhs = Self::integer_promote(lhs_ty);
            let shift_op_ty = widened_op_type(promoted_lhs);
            (shift_op_ty, promoted_lhs.is_unsigned(), promoted_lhs)
        } else {
            let ct = Self::common_type(lhs_ty, rhs_ty);
            let ot = widened_op_type(ct);
            (ot, ct.is_unsigned(), ct)
        };

        let (lhs_val, rhs_val) = if is_shift {
            let shift_lhs_ty = widened_op_type(op_ty);
            let lhs_val = self.lower_expr_with_type(lhs, shift_lhs_ty);
            let rhs_promoted_ty = Self::integer_promote(rhs_ty);
            if self.ubsan_active(super::ubsan::UbsanFlags::SHIFT_EXPONENT)
                || self.ubsan_active(super::ubsan::UbsanFlags::SHIFT_BASE)
            {
                let rhs_full_ty = widened_op_type(rhs_promoted_ty);
                let rhs_full = self.lower_expr_with_type(rhs, rhs_full_ty);
                let rhs_prom = if rhs_full_ty != rhs_promoted_ty {
                    Operand::Value(self.emit_cast_val(rhs_full, rhs_full_ty, rhs_promoted_ty))
                } else {
                    rhs_full
                };
                self.emit_ubsan_shift_checks(
                    *op == BinOp::Shl,
                    lhs_val,
                    shift_lhs_ty,
                    common_ty,
                    rhs_prom,
                    rhs_promoted_ty,
                );
                let shift_rhs_ty = widened_op_type(IrType::I32);
                let rhs_cast = if rhs_full_ty != shift_rhs_ty {
                    Operand::Value(self.emit_cast_val(rhs_full, rhs_full_ty, shift_rhs_ty))
                } else {
                    rhs_full
                };
                (lhs_val, rhs_cast)
            } else {
                // Shift amount is always small; use widened type for consistency
                let shift_rhs_ty = widened_op_type(IrType::I32);
                let rhs_val = self.lower_expr_with_type(rhs, shift_rhs_ty);
                (lhs_val, rhs_val)
            }
        } else {
            let mut lhs_val = self.lower_expr_with_type(lhs, op_ty);
            let mut rhs_val = self.lower_expr_with_type(rhs, op_ty);
            if common_ty == IrType::U32 && !crate::common::types::target_is_32bit() {
                // On 64-bit: zero-extend both operands to ensure correct 64-bit unsigned
                // semantics. All operand types (signed or unsigned, any width <= 32) need
                // truncation to U32 so that 64-bit operations (like divq) see the correct
                // 32-bit unsigned values.
                // On 32-bit: not needed since U32 operations are native width.
                //
                // from_ty must be the operand's ACTUAL type (`op_ty`, which is
                // U32 here: `widened_op_type(U32) == U32`), not the hardcoded
                // I64. The old I64 label made this a type-lying identity cast
                // that simplify could not fold (its chain check requires
                // inner_to == from_ty), so it survived to codegen as a
                // spurious `mov` per comparison operand — the expat/sqlite
                // `mov %esi,%ebp; mov %ebp,%r15d` copy chains. With the
                // correct label the cast is Cast(U32->U32), which simplify
                // folds to a Copy and copy-prop eliminates.
                if lhs_ty.size() <= 4 {
                    let masked = self.emit_cast_val(lhs_val, op_ty, IrType::U32);
                    lhs_val = Operand::Value(masked);
                }
                if rhs_ty.size() <= 4 {
                    let masked = self.emit_cast_val(rhs_val, op_ty, IrType::U32);
                    rhs_val = Operand::Value(masked);
                }
            }
            (lhs_val, rhs_val)
        };
        let dest = self.fresh_value();

        match op {
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let cmp_op = Self::binop_to_cmp(*op, is_unsigned);
                self.emit(Instruction::Cmp {
                    dest,
                    op: cmp_op,
                    lhs: lhs_val,
                    rhs: rhs_val,
                    ty: common_ty,
                });
            }
            _ => {
                let ir_op = Self::binop_to_ir(*op, is_unsigned);
                if self.signed_overflow_traps()
                    && !is_unsigned
                    && common_ty.is_signed()
                    && matches!(ir_op, IrBinOp::Add | IrBinOp::Sub | IrBinOp::Mul)
                {
                    let checked =
                        self.emit_trapv_signed_binop(ir_op, lhs_val, rhs_val, common_ty, op_ty);
                    return self.maybe_narrow_binop_result(checked, op, common_ty);
                }
                if matches!(op, BinOp::Div | BinOp::Mod) {
                    if op_ty.is_float() {
                        self.emit_ubsan_float_div_check(rhs_val, op_ty);
                    } else {
                        self.emit_ubsan_int_div_checks(
                            lhs_val,
                            rhs_val,
                            common_ty,
                            op_ty,
                            is_unsigned,
                        );
                    }
                }
                self.emit(Instruction::BinOp {
                    dest,
                    op: ir_op,
                    lhs: lhs_val,
                    rhs: rhs_val,
                    ty: op_ty,
                });
                // OP-36: tag FP Mul/Add/Sub results with the current
                // statement root so -ffp-contract=on can contract within
                // one source expression and never across statements.
                if matches!(op_ty, IrType::F32 | IrType::F64)
                    && matches!(op, BinOp::Mul | BinOp::Add | BinOp::Sub)
                {
                    self.tag_fp_expr(dest);
                }
            }
        }

        self.maybe_narrow_binop_result(dest, op, common_ty)
    }

    /// Integer promotion: types narrower than int are promoted to int.
    pub(super) fn integer_promote(ty: IrType) -> IrType {
        match ty {
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 => IrType::I32,
            _ => ty,
        }
    }

    /// Convert a comparison BinOp to the corresponding IrCmpOp.
    /// Lanes `lower_vector_cmp` handles: integers and `float`/`double`
    /// (`long double` and `__float128` are not valid vector lanes).
    fn vector_cmp_lane_supported(elem: &CType) -> bool {
        !elem.is_floating() || matches!(elem, CType::Float | CType::Double)
    }

    pub(super) fn binop_to_cmp(op: BinOp, is_unsigned: bool) -> IrCmpOp {
        match (op, is_unsigned) {
            (BinOp::Eq, _) => IrCmpOp::Eq,
            (BinOp::Ne, _) => IrCmpOp::Ne,
            (BinOp::Lt, false) => IrCmpOp::Slt,
            (BinOp::Lt, true) => IrCmpOp::Ult,
            (BinOp::Le, false) => IrCmpOp::Sle,
            (BinOp::Le, true) => IrCmpOp::Ule,
            (BinOp::Gt, false) => IrCmpOp::Sgt,
            (BinOp::Gt, true) => IrCmpOp::Ugt,
            (BinOp::Ge, false) => IrCmpOp::Sge,
            (BinOp::Ge, true) => IrCmpOp::Uge,
            _ => unreachable!("non-comparison BinOp in binop_to_cmp: {:?}", op),
        }
    }

    /// Convert an arithmetic/bitwise BinOp to the corresponding IrBinOp.
    pub(super) fn binop_to_ir(op: BinOp, is_unsigned: bool) -> IrBinOp {
        match (op, is_unsigned) {
            (BinOp::Add, _) => IrBinOp::Add,
            (BinOp::Sub, _) => IrBinOp::Sub,
            (BinOp::Mul, _) => IrBinOp::Mul,
            (BinOp::Div, false) => IrBinOp::SDiv,
            (BinOp::Div, true) => IrBinOp::UDiv,
            (BinOp::Mod, false) => IrBinOp::SRem,
            (BinOp::Mod, true) => IrBinOp::URem,
            (BinOp::BitAnd, _) => IrBinOp::And,
            (BinOp::BitOr, _) => IrBinOp::Or,
            (BinOp::BitXor, _) => IrBinOp::Xor,
            (BinOp::Shl, _) => IrBinOp::Shl,
            (BinOp::Shr, false) => IrBinOp::AShr,
            (BinOp::Shr, true) => IrBinOp::LShr,
            _ => unreachable!("non-arithmetic BinOp in binop_to_ir: {:?}", op),
        }
    }

    fn maybe_narrow_binop_result(&mut self, dest: Value, op: &BinOp, common_ty: IrType) -> Operand {
        // Only narrow integer results; float operations use their exact type.
        if common_ty.is_float() || common_ty.is_128bit() || op.is_comparison() {
            return Operand::Value(dest);
        }
        let wt = widened_op_type(common_ty);
        if common_ty != wt {
            let narrowed = self.emit_cast_val(Operand::Value(dest), wt, common_ty);
            Operand::Value(narrowed)
        } else {
            Operand::Value(dest)
        }
    }

    // -----------------------------------------------------------------------
    // Unary operations
    // -----------------------------------------------------------------------

    pub(super) fn lower_unary_op(&mut self, op: UnaryOp, inner: &Expr) -> Operand {
        match op {
            UnaryOp::Plus => {
                let inner_ct = self.expr_ctype(inner);
                if inner_ct.is_complex() {
                    return self.lower_expr(inner);
                }
                let val = self.lower_expr(inner);
                let inner_ty = self.infer_expr_type(inner);
                let promoted_ty = Self::integer_promote(inner_ty);
                if promoted_ty != inner_ty && inner_ty.is_integer() {
                    let dest = self.emit_cast_val(val, inner_ty, promoted_ty);
                    Operand::Value(dest)
                } else {
                    val
                }
            }
            UnaryOp::Neg => {
                let inner_ct = self.expr_ctype(inner);
                // Vector negation (any element kind) is element-wise.  The
                // scalar path would negate the vector's address, because the
                // IR represents a by-value vector parameter as Ptr until it
                // is loaded: `negq %rax` on the alloca address produced a
                // wild pointer and segfaulted on the reload.  This applied
                // to integer vectors originally (PR 110817 family) but the
                // same bug bites float-element ext vectors (`-v` on f64x1
                // produced `negq %rax` then `mov (%rax), %rax`), so dispatch
                // ALL vector negation through the elementwise lowering.
                // BitNot is integer-only by construction and is handled
                // separately in its own arm.
                if inner_ct.is_vector() {
                    return self.lower_vector_unary(IrUnaryOp::Neg, inner, &inner_ct);
                }
                if inner_ct.is_complex() {
                    let val = self.lower_expr(inner);
                    let ptr = self.operand_to_value(val);
                    return self.lower_complex_neg(ptr, &inner_ct);
                }
                // _Float128 constants are I128 bit patterns (binary128).
                // Float negation flips the SIGN BIT (bit 127), not the
                // integer value: -0x3fff8000... (1.5) must become
                // 0xbfff8000... (-1.5), NOT 0xc0008000... (-3.0). Fold here
                // so no UnaryOp(Neg) with a U128-typed bit pattern ever
                // reaches the generic i128 negator.
                if inner_ct.is_decimal() {
                    // Decimal negation = BID sign-bit flip (bit 63/31/127).
                    // Constants fold directly; D128 variables toggle bit 127
                    // of the U128 carrier (a plain integer xor); D32/D64 go
                    // through a typed alloca round-trip (BinOp on decimal
                    // carriers is reserved for libbid lowering).
                    match inner {
                        Expr::FloatLiteralDecimal(w, bytes, _) => {
                            let mut b = *bytes;
                            match w {
                                32 => b[3] ^= 0x80,
                                64 => b[7] ^= 0x80,
                                _ => b[15] ^= 0x80,
                            }
                            let c = match *w {
                                32 => IrConst::D32(u32::from_le_bytes(b[..4].try_into().unwrap())),
                                64 => IrConst::D64(u64::from_le_bytes(b[..8].try_into().unwrap())),
                                _ => IrConst::I128(u128::from_le_bytes(b) as i128),
                            };
                            return Operand::Const(c);
                        }
                        _ => {}
                    }
                    let val = self.lower_expr(inner);
                    let w =
                        crate::ir::lowering::lower::Lowerer::decimal_width(&inner_ct).unwrap_or(64);
                    if w == 128 {
                        // carrier is U128: xor bit 127 directly
                        let ty = IrType::U128;
                        let dest = self.fresh_value();
                        self.emit(Instruction::BinOp {
                            dest,
                            op: crate::ir::ops::IrBinOp::Xor,
                            lhs: val,
                            rhs: Operand::Const(IrConst::I128(1i128 << 127)),
                            ty,
                        });
                        return Operand::Value(dest);
                    }
                    // D32/D64: alloca store -> integer load -> xor -> store -> load
                    let ty = if w == 32 { IrType::D32 } else { IrType::D64 };
                    let ity = if w == 32 { IrType::I32 } else { IrType::I64 };
                    let tmp = self.fresh_value();
                    self.emit(Instruction::Alloca {
                        dest: tmp,
                        ty,
                        size: w as usize / 8,
                        align: w as usize / 8,
                        volatile: false,
                        semantic_volatile: false,
                    });
                    self.emit(Instruction::Store {
                        volatile: false,
                        val: val.clone(),
                        ptr: tmp,
                        ty,
                        seg_override: crate::common::types::AddressSpace::Default,
                    });
                    let bits = self.fresh_value();
                    self.emit(Instruction::Load {
                        dest: bits,
                        ptr: tmp,
                        ty: ity,
                        seg_override: crate::common::types::AddressSpace::Default,
                        volatile: false,
                    });
                    let xored = self.fresh_value();
                    self.emit(Instruction::BinOp {
                        dest: xored,
                        op: crate::ir::ops::IrBinOp::Xor,
                        lhs: Operand::Value(bits),
                        rhs: Operand::Const(if w == 32 {
                            IrConst::I32(i32::MIN)
                        } else {
                            IrConst::I64(i64::MIN)
                        }),
                        ty: ity,
                    });
                    self.emit(Instruction::Store {
                        volatile: false,
                        val: Operand::Value(xored),
                        ptr: tmp,
                        ty: ity,
                        seg_override: crate::common::types::AddressSpace::Default,
                    });
                    let res = self.fresh_value();
                    self.emit(Instruction::Load {
                        dest: res,
                        ptr: tmp,
                        ty,
                        seg_override: crate::common::types::AddressSpace::Default,
                        volatile: false,
                    });
                    return Operand::Value(res);
                }
                if inner_ct.is_half_float() {
                    if let Expr::FloatLiteralHalf(_, bits, _) = inner {
                        return Operand::Const(IrConst::I16((*bits ^ 0x8000) as i16));
                    }
                    let val = self.lower_expr(inner);
                    let dst = self.emit_binop_val(
                        IrBinOp::Xor,
                        val,
                        Operand::Const(IrConst::I16(0x8000u16 as i16)),
                        IrType::U16,
                    );
                    return Operand::Value(dst);
                }
                if inner_ct == CType::Float128 {
                    // _Float128 negation = toggle sign bit 127. Constants fold
                    // directly; variables go through the F128Neg intrinsic
                    // (a generic UnaryOp Neg on the U128 bit pattern would
                    // wrap the integer instead — -1.5 -> -3.0).
                    if let Expr::FloatLiteralF128(_, bytes, _) = inner {
                        let bits = u128::from_le_bytes(*bytes);
                        let toggled = (bits ^ (1u128 << 127)) as i128;
                        return Operand::Const(IrConst::I128(toggled));
                    }
                    let val = self.lower_expr(inner);
                    let dest = self.fresh_value();
                    self.emit(Instruction::Intrinsic {
                        dest: Some(dest),
                        op: crate::ir::intrinsics::IntrinsicOp::F128Neg,
                        dest_ptr: None,
                        args: vec![val],
                    });
                    return Operand::Value(dest);
                }
                let ty = self.get_expr_type(inner);
                // Compute the negation at the C result type of `-x` — the
                // PROMOTED type of the operand (C11 6.5.3.3p1) — not at the
                // operand's 64-bit IR carrier. The carrier is a storage
                // artefact on LP64 (`12 * 0xFFFFu` is `unsigned int`, but
                // get_expr_type reports I64 because the int literal's carrier
                // is 64-bit); negating at that width computes `-x` mod 2^64
                // instead of mod 2^32, so an unsigned result silently became a
                // negative 64-bit number: `(long long)(-(u + 1))` for
                // `unsigned u = 0xFFFFFFF0u` printed -4294967281 instead of the
                // wrapped 15 (expression fuzzer, seed 11000088). The value type
                // (`value_ir_type`) is the operand's real C type, so the
                // wrapping width is exact, and `value_ir_type` of the result
                // reports the same type (see expr_types.rs).
                let inner_ty = self.value_ir_type(inner);
                let neg_ty = if ty.is_float() || ty.is_128bit() {
                    ty
                } else {
                    widened_op_type(Self::integer_promote(inner_ty))
                };
                let val = self.lower_expr(inner);
                // C integer promotion (C11 6.3.1.1): sign-extend (or zero-extend
                // for unsigned) sub-int types to the operation width before negating.
                // Without this, signed char -13 (0xF3) is zero-extended to 243
                // instead of sign-extended to -13, producing wrong results.
                let val = if !neg_ty.is_float() && inner_ty.size() < neg_ty.size() {
                    Operand::Value(self.emit_cast_val(val, inner_ty, neg_ty))
                } else {
                    val
                };
                let promoted_ty = Self::integer_promote(inner_ty);
                let dest = if self.signed_overflow_traps()
                    && !neg_ty.is_float()
                    && promoted_ty.is_signed()
                {
                    self.emit_trapv_signed_neg(val, promoted_ty, neg_ty)
                } else {
                    let d = self.fresh_value();
                    self.emit(Instruction::UnaryOp {
                        dest: d,
                        op: IrUnaryOp::Neg,
                        src: val,
                        ty: neg_ty,
                    });
                    d
                };
                if !neg_ty.is_float() {
                    self.maybe_narrow(dest, promoted_ty)
                } else {
                    Operand::Value(dest)
                }
            }
            UnaryOp::BitNot => {
                let inner_ct = self.expr_ctype(inner);
                // Integer-element vector bitwise-not: element-wise (see
                // lower_vector_unary; the scalar path would Not the address).
                if inner_ct.is_vector() {
                    if let Some((elem, _)) = inner_ct.vector_info() {
                        if !elem.is_floating() {
                            return self.lower_vector_unary(IrUnaryOp::Not, inner, &inner_ct);
                        }
                    }
                }
                if inner_ct.is_complex() {
                    return self.lower_complex_conj(inner);
                }
                let inner_ty = self.value_ir_type(inner);
                let ty = self.get_expr_type(inner);
                // Same rule as `-x` above: `~x` has the operand's PROMOTED
                // type (C11 6.5.3.3p4), so the complement is computed — and
                // wraps — at that width, never at the 64-bit IR carrier
                // (`(long long)(~(u + 1))` printed -4294967282 instead of 14).
                let not_ty = if ty.is_128bit() {
                    ty
                } else {
                    widened_op_type(Self::integer_promote(inner_ty))
                };
                let val = self.lower_expr(inner);
                // C integer promotion: widen sub-int types before bitwise NOT,
                // same as for Neg above. E.g. ~(signed char -13) must sign-extend
                // -13 to int before complementing, giving 12 (not -244).
                let val = if inner_ty.size() < not_ty.size() {
                    Operand::Value(self.emit_cast_val(val, inner_ty, not_ty))
                } else {
                    val
                };
                let dest = self.fresh_value();
                self.emit(Instruction::UnaryOp {
                    dest,
                    op: IrUnaryOp::Not,
                    src: val,
                    ty: not_ty,
                });
                let promoted_ty = Self::integer_promote(inner_ty);
                self.maybe_narrow(dest, promoted_ty)
            }
            UnaryOp::LogicalNot => {
                let int_ty = crate::common::types::target_int_ir_type();
                let inner_ct = self.expr_ctype(inner);
                if inner_ct.is_soft_float() {
                    // !d == (d == 0) under decimal / _Float128 semantics.
                    let val = self.lower_expr(inner);
                    let truthy = self.lower_soft_float_truthiness(val, &inner_ct);
                    let dest = self.emit_cmp_val(
                        IrCmpOp::Eq,
                        truthy,
                        Operand::Const(IrConst::I32(0)),
                        IrType::I32,
                    );
                    return Operand::Value(dest);
                }
                if inner_ct.is_complex() {
                    // !complex_val => (real == 0) && (imag == 0)
                    let val = self.lower_expr(inner);
                    let ptr = self.operand_to_value(val);
                    let bool_val = self.lower_complex_to_bool(ptr, &inner_ct);
                    // Negate: bool_val is 1 if nonzero, so !complex is
                    // (bool_val == 0). Compare at the boolean's own width
                    // (I32): comparing an I32 value at the target int width
                    // (I64 on x86-64) is a width lie — if the boolean ever
                    // spills to a 4-byte stack slot, the backend's
                    // memory-operand forms would read 8 bytes, pulling
                    // adjacent-slot garbage into the high 32 bits.
                    let dest = self.emit_cmp_val(
                        IrCmpOp::Eq,
                        bool_val,
                        Operand::Const(IrConst::I32(0)),
                        IrType::I32,
                    );
                    Operand::Value(dest)
                } else {
                    let inner_ty = self.infer_expr_type(inner);
                    let val = self.lower_expr(inner);
                    // `!x` is (x == 0) at x's own (promoted) width. Every
                    // Cmp operand must be defined at exactly the width the
                    // compare declares: comparing a 32-bit value at 64-bit
                    // width is only accidentally correct while the value
                    // stays register-resident (x86-64 32-bit ops
                    // zero-extend) and miscompiles once it spills — the
                    // backend substitutes the 4-byte slot into a `cmpq`,
                    // which reads 8 bytes (adjacent-slot garbage). Width
                    // selection:
                    // * sub-int: widen FIRST (narrow ops leave the high
                    //   bits stale; the test must not observe them), then
                    //   test at the widened (I32) width;
                    // * 32-bit ints: test at 32 bits — the low 32 bits
                    //   decide zero-ness, so this is identical to the
                    //   zero-extended 64-bit test, one byte shorter, and
                    //   reads exactly the 4 stored bytes of a small slot;
                    // * 64-bit ints: test at 64 bits — REQUIRED on i686,
                    //   where a 32-bit test would truncate e.g.
                    //   0x1_0000_0000 to zero;
                    // * floats: mask_float_sign_for_truthiness already
                    //   produced a well-typed value (I64 on 64-bit
                    //   targets, I32 boolean on i686 / for F128) — test
                    //   at that type.
                    let (cmp_val, cmp_ty) = if inner_ty.is_float() {
                        let masked = self.mask_float_sign_for_truthiness(val, inner_ty);
                        let t = if crate::common::types::target_is_32bit()
                            || inner_ty == IrType::F128
                        {
                            IrType::I32
                        } else {
                            IrType::I64
                        };
                        (masked, t)
                    } else {
                        match inner_ty {
                            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 => {
                                let w = crate::common::types::widened_op_type(inner_ty);
                                let widened = self.emit_cast_val(val, inner_ty, w);
                                (Operand::Value(widened), w)
                            }
                            IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64 => {
                                (val, inner_ty)
                            }
                            // Pointers and anything else: test at the target
                            // int width when the value is int-sized; preserve
                            // the value's own width when it is genuinely
                            // wider (I128/U128).
                            _ => {
                                if inner_ty.size() > int_ty.size() {
                                    (val, inner_ty)
                                } else {
                                    (val, int_ty)
                                }
                            }
                        }
                    };
                    let cmp_zero = match cmp_ty {
                        IrType::I64 | IrType::U64 => IrConst::I64(0),
                        _ => IrConst::I32(0),
                    };
                    let dest =
                        self.emit_cmp_val(IrCmpOp::Eq, cmp_val, Operand::Const(cmp_zero), cmp_ty);
                    Operand::Value(dest)
                }
            }
            UnaryOp::PreInc | UnaryOp::PreDec => self.lower_pre_inc_dec(inner, op),
            UnaryOp::RealPart => self.lower_complex_real_part(inner),
            UnaryOp::ImagPart => self.lower_complex_imag_part(inner),
        }
    }

    // -----------------------------------------------------------------------
    // Conditional (ternary) operator
    // -----------------------------------------------------------------------

    pub(super) fn lower_conditional(
        &mut self,
        cond: &Expr,
        then_expr: &Expr,
        else_expr: &Expr,
    ) -> Operand {
        // Complex types are represented as pointers to stack-allocated {real, imag}
        // pairs. Both lower_expr() for complex variables and lower_function_call()
        // for complex-returning functions produce Ptr operands. However,
        // get_expr_type() returns the function signature's IR return type (e.g., F64
        // for packed _Complex float on x86-64), creating a mismatch. Force Ptr as
        // the common type when either branch is complex to avoid corrupting pointer
        // values with float casts.
        let then_ct = self.expr_ctype(then_expr);
        let else_ct = self.expr_ctype(else_expr);
        let result_is_complex = then_ct.is_complex() || else_ct.is_complex();

        // Packed vector arms (`vector_simd.rs`): one merge object, no
        // pointer phi + Memcpy.  Total fallback when the shape is not packable.
        if then_ct.is_vector() && else_ct.is_vector() {
            if let Some(result) = self.try_lower_vector_conditional_simd(cond, then_expr, else_expr)
            {
                return result;
            }
        }

        // C23 decimals and _Float128: both arms convert to the UAC common
        // type through the libbid / soft-float helpers (raw IR casts would
        // reinterpret their integer carriers: `0 ? q : 1.5` yielded 0).
        // Mirrors the complex path below, including dead-branch elimination
        // for constant conditions. When the common type is a binary float
        // (the decimal-vs-binary UAC rule), convert_scalar_ctype performs
        // the decimal->binary conversion on each arm.
        let float128_arms = (then_ct == CType::Float128
            || else_ct == CType::Float128
            || then_ct.is_half_float()
            || else_ct.is_half_float())
            && then_ct.is_arithmetic()
            && else_ct.is_arithmetic();
        if then_ct.is_decimal() || else_ct.is_decimal() || float128_arms {
            let common_ct = CType::usual_arithmetic_conversion(&then_ct, &else_ct);
            let common_ir = IrType::from_ctype(&common_ct);
            if let Some(const_val) = self.eval_const_expr(cond) {
                let (live_expr, live_ct) = if self.const_truth(&const_val, cond) {
                    (then_expr, &then_ct)
                } else {
                    (else_expr, &else_ct)
                };
                let live_val = self.lower_expr(live_expr);
                return self.convert_scalar_ctype(
                    live_val,
                    self.get_expr_type(live_expr),
                    live_ct,
                    &common_ct,
                );
            }
            return self.emit_ternary_branch_cond(
                cond,
                common_ir,
                |s| {
                    let v = s.lower_aggregate_rvalue(then_expr);
                    s.convert_scalar_ctype(v, s.get_expr_type(then_expr), &then_ct, &common_ct)
                },
                |s| {
                    let v = s.lower_aggregate_rvalue(else_expr);
                    s.convert_scalar_ctype(v, s.get_expr_type(else_expr), &else_ct, &common_ct)
                },
            );
        }

        // Aggregate-shape decision for the arms (struct, union or GNU vector):
        // such a `?:` needs both arms in the same representation. Compound
        // literals and struct derefs produce alloca addresses while a function
        // call returning a small (<= 8 byte) struct produces packed data in
        // registers, so when one arm produces packed data and the other an
        // address, `needs_structure_load` makes the merge load the packed data
        // from the address-producing arm.  The decision is taken here -- from
        // the arms' C types, before either is lowered, because the
        // constant-condition fold below lowers only the live arm and still has
        // to finish it the way the merge would.  It is restricted to aggregates:
        // expr_produces_packed_struct_data() answers from the return ABI and the
        // size alone, so it is also true for scalar-returning calls.
        let result_is_aggregate = then_ct.is_struct_or_union()
            || then_ct.is_vector()
            || else_ct.is_struct_or_union()
            || else_ct.is_vector();
        let (needs_struct_load, then_produces_packed) = if result_is_aggregate {
            let tp = self.expr_produces_packed_struct_data(then_expr);
            let ep = self.expr_produces_packed_struct_data(else_expr);
            (tp != ep, tp)
        } else {
            (false, false)
        };
        // Constant-fold the condition at lowering time. If the condition is a
        // compile-time constant (e.g., sizeof(x)==4, __builtin_constant_p(v)),
        // skip generating code for the dead branch entirely. This is critical
        // for kernel patterns like hweight_long() where __builtin_constant_p
        // and sizeof checks gate large macro expansions — without folding, the
        // dead branches bloat the IR beyond inlining limits and cause linker
        // errors when always_inline functions can't be inlined.
        if let Some(const_val) = self.eval_const_expr(cond) {
            let is_true = self.const_truth(&const_val, cond);
            let (live_expr, live_ct) = if is_true {
                (then_expr, &then_ct)
            } else {
                (else_expr, &else_ct)
            };
            let live_val = self.lower_aggregate_rvalue(live_expr);
            if result_is_complex {
                // Convert to the common complex type if the branch types differ
                let common_ct = self.common_complex_type(&then_ct, &else_ct);
                return self.convert_to_complex(live_val, live_ct, &common_ct);
            }
            if result_is_aggregate {
                // An aggregate arm already yields the address (or the packed
                // data) the merge below would produce; normalising it needs
                // both arms, and the dead one is not lowered here.
                return live_val;
            }
            // Arm types follow C value semantics (`ternary_arm_type`), exactly
            // as in the non-constant path below -- never storage types. Typing
            // the live arm by its storage width merged `1 ? -1 : 1u` as
            // I64/U64, so the -1 arm kept its sign through a later 64-bit
            // conversion: `(unsigned long long)(1 ? -1 : 1u)` printed
            // 18446744073709551615 and `(long long)` printed -1, where both
            // oracles give 4294967295 (`unsigned int`, C11 6.5.15p5).
            let live_ty = self.ternary_arm_type(live_expr);
            let common_ty = Self::common_type(
                self.ternary_arm_type(then_expr),
                self.ternary_arm_type(else_expr),
            );
            return self.emit_implicit_cast(live_val, live_ty, common_ty);
        }

        // For complex types, both branches produce Ptr values; use Ptr as the
        // alloca/store/load type so we don't emit bogus int-to-float casts.
        // When the branch types differ, convert each to the common complex type.
        if result_is_complex {
            let common_ct = self.common_complex_type(&then_ct, &else_ct);
            return self.emit_ternary_branch_cond(
                cond,
                IrType::Ptr,
                |s| {
                    let v = s.lower_aggregate_rvalue(then_expr);
                    s.convert_to_complex(v, &then_ct, &common_ct)
                },
                |s| {
                    let v = s.lower_aggregate_rvalue(else_expr);
                    s.convert_to_complex(v, &else_ct, &common_ct)
                },
            );
        }

        // Arm types follow C semantics (ternary_arm_type), not storage types:
        // get_expr_type() reports the target-int (I64 on LP64) storage type for
        // integer literals even though C `int`/`unsigned` literals are 32-bit
        // values. Merging on storage types would widen an int ternary that has
        // a constant arm to I64.
        let then_ty = self.ternary_arm_type(then_expr);
        let else_ty = self.ternary_arm_type(else_expr);
        let common_ty = Self::common_type(then_ty, else_ty);

        // Both arms yield the address of the aggregate's bytes: the merge is a
        // pointer whatever the arms' IR value types say (an x87-class call
        // result is typed F128 but lowered to its result buffer's address).
        let both_addresses = result_is_aggregate && !needs_struct_load && !then_produces_packed;
        // The merged packed value has the object's own width: the address
        // arm is loaded at it (a 4-byte vector must not be read as 8 bytes)
        // and the call arm's integer-register value is narrowed to it.
        let effective_ty = if needs_struct_load {
            self.struct_value_size(then_expr)
                .or_else(|| self.struct_value_size(else_expr))
                .map_or_else(
                    crate::common::types::target_int_ir_type,
                    Self::packed_store_type,
                )
        } else if both_addresses {
            IrType::Ptr
        } else {
            common_ty
        };

        self.emit_ternary_branch_cond(
            cond,
            effective_ty,
            |s| {
                let then_val = s.lower_aggregate_rvalue(then_expr);
                if needs_struct_load && !then_produces_packed {
                    // Address-producing branch (compound literal, deref, etc.);
                    // load the packed data to match the other packed-data branch
                    if let Operand::Value(ptr) = then_val {
                        let loaded = s.fresh_value();
                        s.emit(Instruction::Load {
                            volatile: false,
                            dest: loaded,
                            ptr,
                            ty: effective_ty,
                            seg_override: AddressSpace::Default,
                        });
                        Operand::Value(loaded)
                    } else {
                        then_val
                    }
                } else if both_addresses {
                    then_val
                } else {
                    s.emit_implicit_cast(then_val, then_ty, effective_ty)
                }
            },
            |s| {
                let else_val = s.lower_aggregate_rvalue(else_expr);
                if needs_struct_load && then_produces_packed {
                    // Address-producing branch (compound literal, deref, etc.);
                    // load the packed data to match the other packed-data branch
                    if let Operand::Value(ptr) = else_val {
                        let loaded = s.fresh_value();
                        s.emit(Instruction::Load {
                            volatile: false,
                            dest: loaded,
                            ptr,
                            ty: effective_ty,
                            seg_override: AddressSpace::Default,
                        });
                        Operand::Value(loaded)
                    } else {
                        else_val
                    }
                } else if both_addresses {
                    else_val
                } else {
                    s.emit_implicit_cast(else_val, else_ty, effective_ty)
                }
            },
        )
    }

    /// Lower GNU conditional expression: `cond ? : else_expr`
    /// The "then" value is the condition value itself (evaluated once).
    pub(super) fn lower_gnu_conditional(&mut self, cond: &Expr, else_expr: &Expr) -> Operand {
        let cond_val = self.lower_expr(cond);
        let cond_ty = self.ternary_arm_type(cond);
        let else_ty = self.ternary_arm_type(else_expr);

        // Complex types always lower to Ptr; avoid type mismatch with function
        // call return types (e.g., F64 for packed _Complex float).
        let cond_ct = self.expr_ctype(cond);
        let else_ct = self.expr_ctype(else_expr);
        let result_is_complex = cond_ct.is_complex() || else_ct.is_complex();

        if result_is_complex {
            // Complex condition: convert to bool via (real != 0) || (imag != 0)
            let common_ct = self.common_complex_type(&cond_ct, &else_ct);
            let cond_ptr = self.operand_to_value(cond_val);
            let cond_bool_op = self.lower_complex_to_bool(cond_ptr, &cond_ct);
            let cond_bool_val = self.operand_to_value(cond_bool_op);
            return self.emit_ternary_branch(
                Operand::Value(cond_bool_val),
                IrType::Ptr,
                |s| s.convert_to_complex(cond_val, &cond_ct, &common_ct),
                |s| {
                    let v = s.lower_aggregate_rvalue(else_expr);
                    s.convert_to_complex(v, &else_ct, &common_ct)
                },
            );
        }

        // C23 decimals and _Float128: both arms convert to the UAC common
        // type through the libbid / soft-float helpers (same rationale as
        // lower_conditional). The condition value doubles as the "then" arm;
        // test it with the type's own truthiness (+0 == -0), not an integer
        // comparison of its carrier.
        if cond_ct.is_soft_float() || else_ct.is_soft_float() {
            let common_ct = CType::usual_arithmetic_conversion(&cond_ct, &else_ct);
            let common_ir = IrType::from_ctype(&common_ct);
            // Booleanize the condition: soft-float truthiness for decimal /
            // _Float128 conditions, the generic != 0 comparison otherwise (a raw
            // integer is not a valid branch condition).
            let cond_bool_val = if cond_ct.is_soft_float() {
                let truthy = self.lower_soft_float_truthiness(cond_val, &cond_ct);
                self.operand_to_value(truthy)
            } else {
                let int_ty = crate::common::types::target_int_ir_type();
                let zero = if int_ty == IrType::I32 {
                    IrConst::I32(0)
                } else {
                    IrConst::I64(0)
                };
                let b = self.fresh_value();
                self.emit(Instruction::Cmp {
                    dest: b,
                    op: IrCmpOp::Ne,
                    lhs: cond_val,
                    rhs: Operand::Const(zero),
                    ty: int_ty,
                });
                b
            };
            return self.emit_ternary_branch(
                Operand::Value(cond_bool_val),
                common_ir,
                |s| s.convert_scalar_ctype(cond_val, cond_ty, &cond_ct, &common_ct),
                |s| {
                    let v = s.lower_aggregate_rvalue(else_expr);
                    s.convert_scalar_ctype(v, s.get_expr_type(else_expr), &else_ct, &common_ct)
                },
            );
        }

        let common_ty = Self::common_type(cond_ty, else_ty);

        // Convert condition to boolean for branching
        let int_ty = crate::common::types::target_int_ir_type();
        let zero = if int_ty == IrType::I32 {
            IrConst::I32(0)
        } else {
            IrConst::I64(0)
        };
        let cond_bool = self.fresh_value();
        self.emit(Instruction::Cmp {
            dest: cond_bool,
            op: IrCmpOp::Ne,
            lhs: cond_val,
            rhs: Operand::Const(zero),
            ty: int_ty,
        });

        self.emit_ternary_branch(
            Operand::Value(cond_bool),
            common_ty,
            |s| s.emit_implicit_cast(cond_val, cond_ty, common_ty),
            |s| {
                let else_val = s.lower_aggregate_rvalue(else_expr);
                s.emit_implicit_cast(else_val, else_ty, common_ty)
            },
        )
    }

    /// C-semantic type of an expression when used as a ternary/branch arm.
    ///
    /// get_expr_type() reports the *storage* type, which is the target int
    /// (I64 on LP64) for integer literals even though C `int`/`unsigned`
    /// literals are 32-bit values. A ternary that merges such a literal with
    /// a 32-bit operand would otherwise promote the whole result to I64 and
    /// force 64-bit cmovs/selects. When the arm's C type is a 32-bit integer
    /// but its storage is 64-bit, report the C type so the merged (common)
    /// type and resulting Select stay 32-bit. Pointer arms report Ptr.
    pub(super) fn ternary_arm_type(&self, e: &Expr) -> IrType {
        if self.expr_is_pointer(e) {
            return IrType::Ptr;
        }
        let ty = self.get_expr_type(e);
        match self.expr_ctype(e) {
            CType::Int if ty == IrType::I64 => IrType::I32,
            CType::UInt if ty == IrType::I64 || ty == IrType::U64 => IrType::U32,
            _ => ty,
        }
    }

    /// Store an arm value into a ternary merge slot, narrowing integer
    /// constants to the slot type first.
    ///
    /// Integer literals are lowered with the target-int (I64 on LP64)
    /// representation regardless of C type, so a constant arm stored into a
    /// natural-width (e.g. I32) slot would carry an I64 constant unless it is
    /// narrowed here. narrowing keeps mem2reg's Phi, and therefore the
    /// Select/cmov, at the natural width.
    fn emit_ternary_merge_store(&mut self, val: Operand, ptr: Value, ty: IrType) {
        // Integer literals are lowered at target-int width; float literals
        // may be F64 even when the slot is F32 (or vice-versa via promotion).
        // Narrow/convert constants to the exact slot type so the Store's
        // value type matches its slot type — otherwise we would emit a
        // type-incorrect Store (F64 const into F32 slot) which is UB in the
        // IR and miscompiles on backends that trust the Store's ty.
        let val = match val {
            Operand::Const(c) if ty.is_integer() => Operand::Const(c.narrowed_to(ty)),
            Operand::Const(c) if matches!(ty, IrType::F32 | IrType::F64) => {
                Operand::Const(c.coerce_to(ty))
            }
            other => other,
        };
        // Defensive: after conversion the constant's IR type must match the
        // slot type for the float cases we just handled.
        #[cfg(debug_assertions)]
        if let Operand::Const(ref c) = val {
            if matches!(ty, IrType::F32 | IrType::F64) {
                let const_ty = match c {
                    crate::ir::reexports::IrConst::F32(_) => IrType::F32,
                    crate::ir::reexports::IrConst::F64(_) => IrType::F64,
                    _ => ty,
                };
                debug_assert_eq!(
                    const_ty, ty,
                    "ternary merge: float const type {:?} must match slot {:?}",
                    const_ty, ty
                );
            }
        }
        self.emit(Instruction::Store {
            volatile: false,
            val,
            ptr,
            ty,
            seg_override: AddressSpace::Default,
        });
    }

    /// Choose the stack-slot (merge) type for a conditional-expression alloca.
    ///
    /// The slot type becomes the mem2reg phi type, which in turn becomes the
    /// Select type the backend lowers to a cmov/move. Forcing every narrow
    /// scalar through the target-int (I64-on-LP64) slot made `int` conditionals
    /// materialize as I64 selects — 64-bit cmovs/moves plus redundant
    /// widen/narrow Cast pairs around the select — whereas C `int` is 4 bytes
    /// and GCC/Clang/ICX keep such selects 32-bit. Keeping the exact scalar
    /// type for register-int widths mirrors the i686 path (where `int` already
    /// maps to the 4-byte target int), so LP64 `int` selects stay I32.
    /// Binary32/64 floats likewise keep their exact type: an I64-typed select
    /// over F64 arms is GPR-homed by RA, starving the S05 FP-select blend
    /// (which needs an XMM dest or XMM false arm) and degrading to GPR cmov
    /// + movq round-trips on FP data. Exact float slots keep FP merges in
    /// XMM end to end; bitwise-identical (blends/cmovs select bit patterns,
    /// never arithmetic values, so NaN payloads survive).
    /// Unchanged: >8-byte aggregates (I128/F128/vectors), sub-int types
    /// (I8/I16 keep their historical widening), and pointers (GPR either
    /// way; no blend applies).
    fn ternary_merge_slot(result_ty: IrType) -> (IrType, usize) {
        let int_ty = crate::common::types::target_int_ir_type();
        let int_size = int_ty.size();
        if result_ty.size() > int_size {
            // Wide aggregates: keep the exact (large) type for store/load width.
            (result_ty, result_ty.size())
        } else if result_ty.is_integer() && (result_ty.size() == 4 || result_ty.size() == int_size)
        {
            // `int` / target-width scalar integers: exact type. On LP64 this is
            // the I32 case (I64 already equals int_ty); on i686 both coincide
            // with prior behavior.
            (result_ty, result_ty.size())
        } else if matches!(result_ty, IrType::F32 | IrType::F64) {
            // Binary32/64 floats: exact type (see doc comment: keeps FP
            // merges XMM-homed so S05 blending can fire). Deliberately not
            // `is_float()`: F128 keeps the wide-aggregate arm above and
            // decimals keep the historical slot below (both untouched).
            (result_ty, result_ty.size())
        } else {
            // Sub-int types, pointers: historical target-int slot.
            (int_ty, result_ty.size().max(int_size))
        }
    }

    /// Shared helper for ternary branch patterns (conditional and GNU conditional).
    /// Evaluates `then_fn` in the true branch and `else_fn` in the false branch,
    /// stores both results to an alloca, and returns the loaded result.
    /// ms178: Ternary whose condition is an arbitrary C expression lowered via
    /// `lower_condition_branch` (cmp; jcc branch tree for && / || chains).
    fn emit_ternary_branch_cond(
        &mut self,
        cond_expr: &Expr,
        result_ty: IrType,
        then_fn: impl FnOnce(&mut Self) -> Operand,
        else_fn: impl FnOnce(&mut Self) -> Operand,
    ) -> Operand {
        // Use emit_entry_alloca so the alloca is in the entry block, ensuring
        // mem2reg can promote it to SSA/Phi form.
        let (alloca_ty, alloca_size) = Self::ternary_merge_slot(result_ty);
        let result_alloca = self.emit_entry_alloca(alloca_ty, alloca_size, 0, false);

        let then_label = self.fresh_label();
        let else_label = self.fresh_label();
        let end_label = self.fresh_label();

        self.lower_condition_branch(cond_expr, then_label, else_label);

        self.start_block(then_label);
        let then_val = then_fn(self);
        self.emit_ternary_merge_store(then_val, result_alloca, alloca_ty);
        self.terminate(Terminator::Branch(end_label));

        self.start_block(else_label);
        let else_val = else_fn(self);
        self.emit_ternary_merge_store(else_val, result_alloca, alloca_ty);
        self.terminate(Terminator::Branch(end_label));

        self.start_block(end_label);
        let result = self.fresh_value();
        self.emit(Instruction::Load {
            volatile: false,
            dest: result,
            ptr: result_alloca,
            ty: alloca_ty,
            seg_override: AddressSpace::Default,
        });
        Operand::Value(result)
    }

    fn emit_ternary_branch(
        &mut self,
        cond: Operand,
        result_ty: IrType,
        then_fn: impl FnOnce(&mut Self) -> Operand,
        else_fn: impl FnOnce(&mut Self) -> Operand,
    ) -> Operand {
        // Use emit_entry_alloca so the alloca is in the entry block, ensuring
        // mem2reg can promote it to SSA/Phi form. Previously this used self.emit()
        // which placed the alloca in the current block — if the expression was inside
        // nested control flow (e.g., inside a loop or if body), the alloca would
        // be in a non-entry block and mem2reg would refuse to promote it.
        //
        // Use the actual result type for the alloca size so that wider types like
        // long double (F128, 16 bytes) and __int128 are stored correctly.
        let (alloca_ty, alloca_size) = Self::ternary_merge_slot(result_ty);
        let result_alloca = self.emit_entry_alloca(alloca_ty, alloca_size, 0, false);

        let then_label = self.fresh_label();
        let else_label = self.fresh_label();
        let end_label = self.fresh_label();

        self.terminate(Terminator::CondBranch {
            cond,
            true_label: then_label,
            false_label: else_label,
        });

        self.start_block(then_label);
        let then_val = then_fn(self);
        self.emit_ternary_merge_store(then_val, result_alloca, alloca_ty);
        self.terminate(Terminator::Branch(end_label));

        self.start_block(else_label);
        let else_val = else_fn(self);
        self.emit_ternary_merge_store(else_val, result_alloca, alloca_ty);
        self.terminate(Terminator::Branch(end_label));

        self.start_block(end_label);
        let result = self.fresh_value();
        self.emit(Instruction::Load {
            volatile: false,
            dest: result,
            ptr: result_alloca,
            ty: alloca_ty,
            seg_override: AddressSpace::Default,
        });
        Operand::Value(result)
    }

    // -----------------------------------------------------------------------
    // Short-circuit logical operators
    // -----------------------------------------------------------------------

    fn lower_short_circuit(&mut self, lhs: &Expr, rhs: &Expr, is_and: bool) -> Operand {
        // Use target-appropriate int type: I32 on ILP32 (i686), I64 on LP64
        let int_ty = crate::common::types::target_int_ir_type();
        let int_size = if int_ty == IrType::I32 { 4 } else { 8 };
        let make_int_const = |v: i64| -> IrConst {
            if int_ty == IrType::I32 {
                IrConst::I32(v as i32)
            } else {
                IrConst::I64(v)
            }
        };

        // FLAT short-circuit lowering. `a || b || c` parses as `(a || b) || c`;
        // the old per-link lowering built a right-nested value tree (one
        // alloca + branch diamond per link), so the intermediate links were
        // DATA (selected as the next link's false arm) and materialized as
        // setcc/cmov chains even when the whole result only fed a branch.
        // Flatten left-associative runs of the SAME operator into ONE branch
        // sequence with ONE merge value — GCC/ICX's shape for Expat's
        // `nameLength` (cmp;ja chains, zero boolean materialization).
        let mut ops: Vec<&Expr> = Vec::with_capacity(4);
        collect_flat_sc_operands(lhs, is_and, &mut ops);
        collect_flat_sc_operands(rhs, is_and, &mut ops);

        // Drop constant identity operands (false for `||`, true for `&&`):
        // they are pure (eval_const_expr has no side effects) and contribute
        // nothing to the result. A constant that DECIDES the chain (true for
        // `||`, false for `&&`) short-circuits: evaluate the surviving
        // operands before it for side effects, then return the constant.
        let mut kept: Vec<&Expr> = Vec::with_capacity(ops.len());
        for op in &ops {
            match self.eval_const_expr(op) {
                Some(c) => {
                    let truthy = self.const_truth(&c, op);
                    // `||` short-circuits on true; `&&` on false.
                    if truthy != is_and {
                        for &k in &kept {
                            let _ = self.lower_condition_expr(k);
                        }
                        return Operand::Const(make_int_const(if is_and { 0 } else { 1 }));
                    }
                }
                None => kept.push(op),
            }
        }
        if kept.is_empty() {
            // Every operand was an identity constant (a||b||0 with a=b=0 => 0;
            // a&&b&&1 with a=b=1 => 1).
            return Operand::Const(make_int_const(if is_and { 1 } else { 0 }));
        }
        if kept.len() == 2 {
            if let Some(value) = fold_comparison_pair(kept[0], kept[1], is_and) {
                return Operand::Const(make_int_const(i64::from(value)));
            }
        }

        // The LAST operand's value flows out as data, so it must be a
        // normalized 0/1 boolean. A comparison / logical-NOT already yields
        // 0/1; anything else gets the `!= 0` normalization (same rule as the
        // old RHS handling — avoids a redundant re-compare per condition).
        let last = *kept.last().unwrap();
        let last_is_normalized_bool = matches!(last, Expr::BinaryOp(op, _, _, _) if op.is_comparison())
            || matches!(last, Expr::UnaryOp(UnaryOp::LogicalNot, _, _));
        let lower_last_bool = |slf: &mut Self| -> Operand {
            let val = slf.lower_condition_expr(last);
            if last_is_normalized_bool {
                // C comparisons/logical-not have int value semantics, while
                // the IR Cmp result is a one-byte boolean. Widen explicitly
                // before it enters the I64 short-circuit result slot/phi;
                // otherwise phi elimination emits a byte copy into a 64-bit
                // home and leaves the upper bits undefined.
                slf.emit_implicit_cast(val, IrType::U8, int_ty)
            } else {
                // The compare below reads at `int_ty`, which is the machine
                // word -- I64 on LP64. An operand defined narrower (a call
                // returning `int`, a `short` load, a `char`) may not simply be
                // re-read at 64 bits: the backend spills the 4 bytes the value
                // actually has and reloads 8, so the branch keys on whatever
                // the stack held above it. Measured on x86-64 at -O0 before
                // this clamp: `int main(void) { return 1 != 1 || h(); }` with
                // `int h(void) { return 0; }` returned 1, gcc returned 0.
                // Widen explicitly instead -- sign- or zero-extended by the
                // operand's own type, so zero-ness is exactly preserved and no
                // stack round trip is involved. Float operands are left alone:
                // their truthiness is not an int truncation of the value.
                let narrow_int = matches!(
                    slf.infer_expr_type(last),
                    IrType::I8 | IrType::I16 | IrType::I32 | IrType::U8 | IrType::U16 | IrType::U32
                ) && int_ty == IrType::I64;
                let val = if narrow_int {
                    slf.emit_implicit_cast(val, slf.infer_expr_type(last), int_ty)
                } else {
                    val
                };
                Operand::Value(slf.emit_cmp_val(
                    IrCmpOp::Ne,
                    val,
                    Operand::Const(make_int_const(0)),
                    int_ty,
                ))
            }
        };

        if kept.len() == 1 {
            return lower_last_bool(self);
        }

        // Flat branch chain: store the default, branch on each leading
        // operand, store the normalized last operand, merge and load.
        let result_alloca = self.emit_entry_alloca(int_ty, int_size, 0, false);
        let end_label = self.fresh_label();

        let default_val = if is_and { 0 } else { 1 };
        self.emit(Instruction::Store {
            volatile: false,
            val: Operand::Const(make_int_const(default_val)),
            ptr: result_alloca,
            ty: int_ty,
            seg_override: AddressSpace::Default,
        });

        let n = kept.len();
        for op in kept.iter().take(n - 1) {
            let next_label = self.fresh_label();
            let (true_label, false_label) = if is_and {
                (next_label, end_label)
            } else {
                (end_label, next_label)
            };
            let cond = self.lower_condition_expr(op);
            self.terminate(Terminator::CondBranch {
                cond,
                true_label,
                false_label,
            });
            self.start_block(next_label);
        }

        let last_bool = lower_last_bool(self);
        self.emit(Instruction::Store {
            volatile: false,
            val: last_bool,
            ptr: result_alloca,
            ty: int_ty,
            seg_override: AddressSpace::Default,
        });
        self.terminate(Terminator::Branch(end_label));

        self.start_block(end_label);
        let result = self.fresh_value();
        self.emit(Instruction::Load {
            volatile: false,
            dest: result,
            ptr: result_alloca,
            ty: int_ty,
            seg_override: AddressSpace::Default,
        });
        Operand::Value(result)
    }

    // Increment/decrement operators
    // -----------------------------------------------------------------------

    pub(super) fn lower_pre_inc_dec(&mut self, inner: &Expr, op: UnaryOp) -> Operand {
        let is_inc = op == UnaryOp::PreInc;
        self.lower_inc_dec_impl(inner, is_inc, true)
    }

    pub(super) fn lower_post_inc_dec(&mut self, inner: &Expr, op: PostfixOp) -> Operand {
        let is_inc = op == PostfixOp::PostInc;
        self.lower_inc_dec_impl(inner, is_inc, false)
    }

    pub(super) fn lower_inc_dec_impl(
        &mut self,
        inner: &Expr,
        is_inc: bool,
        return_new: bool,
    ) -> Operand {
        // `discard_expr_result` reaches here set only when this inc/dec is
        // the discarded top-level expression (`lower_expr_unmaterialized`).
        // It describes this expression alone: the operand's subexpressions
        // still need their values, so it is cleared while the operand is
        // lowered. Otherwise the `p++` in `(p++)->w++;` also took the
        // discarded-result path, yielded the incremented pointer, and the
        // increment landed in the next element.
        let discard = std::mem::replace(&mut self.discard_expr_result, false);
        let result = self.lower_inc_dec_operand(inner, is_inc, return_new, discard);
        self.discard_expr_result = discard;
        result
    }

    fn lower_inc_dec_operand(
        &mut self,
        inner: &Expr,
        is_inc: bool,
        return_new: bool,
        discard: bool,
    ) -> Operand {
        if let Some(result) = self.try_lower_bitfield_inc_dec(inner, is_inc, return_new) {
            return result;
        }

        // Vector ++/--: per GCC vector extensions the update is element-wise
        // (v ± 1 with the scalar splatted to all lanes).  A vector lvalue
        // lowers to its base address, so the generic pointer arm below would
        // step the whole object by sizeof(vector) and corrupt every lane
        // (gcc.c-torture pr123753: `u.w--` yielded 0xfff8 in lane 0 instead
        // of 0xffff).
        let inner_ct = self.expr_ctype(inner);
        if inner_ct.is_vector() {
            return self.lower_vector_inc_dec(inner, is_inc, return_new, discard, &inner_ct);
        }

        let ty = self.get_expr_type(inner);

        // _Float128 lives in an integer carrier: the step is binary128 1.0
        // through the soft-float helpers, never an integer add of 1 to the
        // bit pattern.
        if inner_ct.is_half_float() {
            if let Some(lv) = self.lower_lvalue_for_mutation(inner) {
                let loaded = self.load_lvalue_typed(&lv, ty);
                let loaded_val = self.operand_to_value(loaded);
                let f = self.emit_half_to_f32(Operand::Value(loaded_val), &inner_ct);
                let f_step = self.emit_binop_val(
                    if is_inc { IrBinOp::Add } else { IrBinOp::Sub },
                    Operand::Value(f),
                    Operand::Const(IrConst::F32(1.0)),
                    IrType::F32,
                );
                let result = self.emit_f32_to_half(Operand::Value(f_step), &inner_ct);
                self.store_lvalue_typed(&lv, Operand::Value(result), ty);
                return if return_new || discard {
                    Operand::Value(result)
                } else {
                    Operand::Value(loaded_val)
                };
            }
            return self.lower_expr(inner);
        }
        if inner_ct == CType::Float128 {
            if let Some(lv) = self.lower_lvalue_for_mutation(inner) {
                let loaded = self.load_lvalue_typed(&lv, ty);
                let loaded_val = self.operand_to_value(loaded);
                let one = u128::from_le_bytes(
                    crate::common::long_double::f64_to_f128_bytes_lossless(1.0),
                );
                let helper = if is_inc { "__addtf3" } else { "__subtf3" };
                let result = self.emit_f128_binop_call(
                    helper,
                    Operand::Value(loaded_val),
                    Operand::Const(IrConst::I128(one as i128)),
                );
                self.store_lvalue_typed(&lv, Operand::Value(result), ty);
                return if return_new || discard {
                    Operand::Value(result)
                } else {
                    Operand::Value(loaded_val)
                };
            }
            return self.lower_expr(inner);
        }

        if let Some(lv) = self.lower_lvalue_for_mutation(inner) {
            let (step, binop_ty) = self.inc_dec_step_and_type(ty, inner);
            let ir_op = if is_inc { IrBinOp::Add } else { IrBinOp::Sub };
            let promoted_ty = Self::integer_promote(ty);
            let traps = self.signed_overflow_traps()
                && !self.is_bool_lvalue(inner)
                && ty != IrType::Ptr
                && ty.size() >= 4
                && promoted_ty.is_signed();
            // `x++` on an `_Atomic` object is one read-modify-write (C11
            // 6.5.2.4p2): a locked add where the step is an integer one, a
            // compare-exchange loop around the computation below for a
            // floating object, a `_Bool` and the trapping form. See
            // `atomic_access`.
            let atomic = self.atomic_target(&lv, ty).map(|ptr| {
                let rmw = (!traps
                    && (ty == IrType::Ptr || ty.is_integer())
                    && !self.is_bool_lvalue(inner))
                .then(|| {
                    let op = if is_inc {
                        AtomicRmwOp::Add
                    } else {
                        AtomicRmwOp::Sub
                    };
                    (op, step)
                });
                self.begin_atomic_update(ptr, ty, rmw)
            });
            let loaded = match &atomic {
                Some((_, old)) => *old,
                None => self.load_lvalue_typed(&lv, ty),
            };
            let loaded_val = self.operand_to_value(loaded);

            // The loaded value is an SSA definition and is therefore already
            // the stable result of a post-inc/dec expression.  Keep it in SSA
            // instead of forcing every evaluated post-inc/dec through a
            // non-promotable stack home.  The latter was an old workaround for
            // backend copy coalescing, but it both obscured the true live range
            // and generated a store/load pair on every loop iteration.
            let result = if traps {
                let lhs_op = if ty.size() < binop_ty.size() {
                    Operand::Value(self.emit_cast_val(Operand::Value(loaded_val), ty, binop_ty))
                } else {
                    Operand::Value(loaded_val)
                };
                self.emit_trapv_signed_binop(ir_op, lhs_op, step, promoted_ty, binop_ty)
            } else {
                self.emit_binop_val(ir_op, Operand::Value(loaded_val), step, binop_ty)
            };
            let store_op = if self.is_bool_lvalue(inner) {
                self.emit_bool_normalize_typed(Operand::Value(result), binop_ty)
            } else if ty != binop_ty && ty.is_integer() && binop_ty.is_integer() {
                self.emit_implicit_cast(Operand::Value(result), binop_ty, ty)
            } else {
                Operand::Value(result)
            };
            match atomic {
                Some((update, old)) => self.finish_atomic_update(update, old, store_op),
                None => self.store_lvalue_typed(&lv, store_op, ty),
            }
            if return_new {
                return store_op;
            }
            // A discarded result needs no old value.  Otherwise the pre-update
            // load is exactly the value required by C post-inc/dec semantics.
            if discard {
                return store_op;
            }
            return Operand::Value(loaded_val);
        }
        self.lower_expr(inner)
    }

    /// Lower vector `++`/`--` (pre- and post-forms) element-wise, per GCC
    /// vector extensions: `v++` ≡ `tmp = v; v = v + 1;` with the scalar 1
    /// splatted to every lane.  The result operand follows the vector-value
    /// convention of `lower_vector_binary_op` (an address): the updated
    /// object for the pre-form / discarded post-form, and a fresh
    /// element-wise snapshot for a *used* post-form so callers observe the
    /// pre-update value (C11 6.5.2.4).
    fn lower_vector_inc_dec(
        &mut self,
        inner: &Expr,
        is_inc: bool,
        return_new: bool,
        discard: bool,
        vec_ct: &CType,
    ) -> Operand {
        let (elem_ct, num_elems) = match vec_ct.vector_info() {
            Some(v) => v,
            None => return self.lower_expr(inner),
        };
        let total_size = vec_ct.size();
        let elem_ir_ty = Self::vector_elem_ir_type(elem_ct);
        let ir_op = if is_inc { IrBinOp::Add } else { IrBinOp::Sub };
        let (step, binop_ty): (IrConst, IrType) = if elem_ct.is_floating() {
            match elem_ir_ty {
                IrType::F32 => (IrConst::F32(1.0), IrType::F32),
                IrType::F128 => (IrConst::long_double(1.0), IrType::F128),
                _ => (IrConst::F64(1.0), IrType::F64),
            }
        } else {
            let wt = widened_op_type(elem_ir_ty);
            if wt == IrType::I32 {
                (IrConst::I32(1), IrType::I32)
            } else {
                (IrConst::I64(1), IrType::I64)
            }
        };
        let lv = match self.lower_lvalue_for_mutation(inner) {
            Some(lv) => lv,
            None => return self.lower_expr(inner),
        };
        let volatile = lv.volatile || self.expr_access_is_volatile(inner);
        let seg = self.lvalue_addr_space(&lv);
        let base = self.lvalue_addr(&lv);

        let old_copy = if !return_new && !discard {
            let old_alloca =
                self.emit_entry_alloca(IrType::Ptr, total_size, self.ctype_align(vec_ct), false);
            self.zero_init_alloca(old_alloca, total_size);
            for lane in 0..num_elems {
                let old = self.load_vector_lane(base, vec_ct, lane, seg, volatile);
                self.store_vector_lane(
                    old_alloca,
                    vec_ct,
                    lane,
                    old,
                    elem_ir_ty,
                    AddressSpace::Default,
                    false,
                );
            }
            Some(old_alloca)
        } else {
            None
        };

        for lane in 0..num_elems {
            let current = self.load_vector_lane(base, vec_ct, lane, seg, volatile);
            let current = if binop_ty != elem_ir_ty {
                self.emit_implicit_cast(current, elem_ir_ty, binop_ty)
            } else {
                current
            };
            let updated = self.emit_binop_val(ir_op, current, Operand::Const(step), binop_ty);
            self.store_vector_lane(
                base,
                vec_ct,
                lane,
                Operand::Value(updated),
                binop_ty,
                seg,
                volatile,
            );
        }

        if return_new {
            Operand::Value(base)
        } else {
            match old_copy {
                Some(old) => Operand::Value(old),
                None => Operand::Value(base),
            }
        }
    }

    fn try_lower_bitfield_inc_dec(
        &mut self,
        inner: &Expr,
        is_inc: bool,
        return_new: bool,
    ) -> Option<Operand> {
        let (field_addr, storage_ty, bit_offset, bit_width, sso, seg) =
            self.resolve_bitfield_lvalue(inner)?;

        let is_vol = self.expr_access_is_volatile(inner);
        let current_val = self.extract_bitfield_from_addr(
            field_addr, storage_ty, bit_offset, bit_width, sso, is_vol, seg,
        );
        let current_ty = crate::ir::lowering::expr_types::bitfield_promoted_type(
            storage_ty,
            Some((bit_offset, bit_width)),
        );

        let is_bool = self.is_bool_lvalue(inner);
        let ir_op = if is_inc { IrBinOp::Add } else { IrBinOp::Sub };
        let wt = widened_op_type(Self::bitfield_arithmetic_type(storage_ty, bit_width));
        let current_casted = self.emit_implicit_cast(current_val, current_ty, wt);
        let one = if wt.size() == 8 {
            IrConst::I64(1)
        } else {
            IrConst::I32(1)
        };
        let result = self.emit_binop_val(ir_op, current_casted, Operand::Const(one), wt);

        let store_val = if is_bool {
            let truth = self.emit_bool_normalize_typed(Operand::Value(result), wt);
            self.emit_implicit_cast(truth, IrType::I32, storage_ty)
        } else {
            self.emit_implicit_cast(Operand::Value(result), wt, storage_ty)
        };

        self.store_bitfield(
            field_addr,
            storage_ty,
            bit_offset,
            bit_width,
            store_val,
            self.expr_access_is_volatile(inner),
            sso,
            seg,
        );

        if return_new {
            Some(self.truncate_to_bitfield_value(
                store_val,
                storage_ty,
                bit_width,
                storage_ty.is_signed(),
            ))
        } else {
            Some(current_val)
        }
    }

    fn inc_dec_step_and_type(&self, ty: IrType, expr: &Expr) -> (Operand, IrType) {
        if ty == IrType::Ptr {
            let ptr_int_ty = crate::common::types::target_int_ir_type();
            // A pointer to a VLA steps by its runtime pointee size, as in
            // `p + 1` (try_lower_pointer_arithmetic).
            if let Some(stride) = self.get_vla_stride_for_subscript(expr) {
                return (Operand::Value(stride), ptr_int_ty);
            }
            let elem_size = self.get_pointer_elem_size_from_expr(expr);
            (
                Operand::Const(IrConst::ptr_int(elem_size as i64)),
                ptr_int_ty,
            )
        } else if ty == IrType::F64 {
            (Operand::Const(IrConst::F64(1.0)), IrType::F64)
        } else if ty == IrType::F32 {
            (Operand::Const(IrConst::F32(1.0)), IrType::F32)
        } else if ty == IrType::F128 {
            (Operand::Const(IrConst::long_double(1.0)), IrType::F128)
        } else if ty == IrType::I128 || ty == IrType::U128 {
            (Operand::Const(IrConst::I128(1)), ty)
        } else {
            // For regular integer types, use the widened operation type for arithmetic.
            // On 64-bit, this is I64; on 32-bit, this is I32 (or I64 for I64/U64).
            // The caller truncates back to the variable's type after the operation.
            let wt = widened_op_type(ty);
            let one = if wt == IrType::I32 {
                IrConst::I32(1)
            } else {
                IrConst::I64(1)
            };
            (Operand::Const(one), wt)
        }
    }
}

/// Collect the flat operand list of a left-associative short-circuit chain of
/// ONE operator (`&&` or `||`). A nested chain of the OTHER operator is kept
/// as a single operand (it evaluates as a unit with its own merge).
/// Ordering-relation mask for a side-effect-free scalar comparison.
/// Bits are {less, equal, greater}. Operands are returned separately so two
/// comparisons can be aligned (including reversed operand order).
fn simple_comparison(expr: &Expr) -> Option<(u8, &Expr, &Expr)> {
    let Expr::BinaryOp(op, lhs, rhs, _) = expr else {
        return None;
    };
    let mask = match op {
        BinOp::Eq => 0b010,
        BinOp::Ne => 0b101,
        BinOp::Lt => 0b001,
        BinOp::Le => 0b011,
        BinOp::Gt => 0b100,
        BinOp::Ge => 0b110,
        _ => return None,
    };
    Some((mask, lhs, rhs))
}

fn same_simple_scalar(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Identifier(a, _), Expr::Identifier(b, _)) => a == b,
        (Expr::IntLiteral(a, _), Expr::IntLiteral(b, _))
        | (Expr::LongLiteral(a, _), Expr::LongLiteral(b, _))
        | (Expr::LongLongLiteral(a, _), Expr::LongLongLiteral(b, _)) => a == b,
        (Expr::UIntLiteral(a, _), Expr::UIntLiteral(b, _))
        | (Expr::ULongLiteral(a, _), Expr::ULongLiteral(b, _))
        | (Expr::ULongLongLiteral(a, _), Expr::ULongLongLiteral(b, _)) => a == b,
        _ => false,
    }
}

/// Fold a two-comparison && contradiction or || tautology. The operand
/// restriction proves both comparisons side-effect-free, so replacing the
/// complete pair does not suppress observable evaluation.
pub(super) fn fold_comparison_pair(a: &Expr, b: &Expr, is_and: bool) -> Option<bool> {
    let (ma, al, ar) = simple_comparison(a)?;
    let (mut mb, bl, br) = simple_comparison(b)?;
    if same_simple_scalar(al, bl) && same_simple_scalar(ar, br) {
        // already aligned
    } else if same_simple_scalar(al, br) && same_simple_scalar(ar, bl) {
        // Reverse less/greater when swapping operand order.
        mb = (mb & 0b010) | ((mb & 0b001) << 2) | ((mb & 0b100) >> 2);
    } else {
        return None;
    }
    if is_and && (ma & mb) == 0 {
        Some(false)
    } else if !is_and && (ma | mb) == 0b111 {
        Some(true)
    } else {
        None
    }
}

fn collect_flat_sc_operands<'a>(expr: &'a Expr, is_and: bool, ops: &mut Vec<&'a Expr>) {
    if let Expr::BinaryOp(op, lhs, rhs, _) = expr {
        let same_op = if is_and {
            *op == BinOp::LogicalAnd
        } else {
            *op == BinOp::LogicalOr
        };
        if same_op {
            collect_flat_sc_operands(lhs, is_and, ops);
            collect_flat_sc_operands(rhs, is_and, ops);
            return;
        }
    }
    ops.push(expr);
}
