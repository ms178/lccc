//! Switch/case/default statement lowering.
//!
//! Handles the full switch dispatch pipeline: evaluating the controlling expression,
//! setting up the switch context, collecting case/default labels during body lowering,
//! and emitting the dispatch chain (Switch terminator for exact cases, if-else chain
//! for GNU case ranges).

use super::definitions::SwitchFrame;
use super::lower::Lowerer;
use crate::common::source::Span;
use crate::common::types::{AddressSpace, IrType};
use crate::frontend::parser::ast::{Expr, Label, Stmt};
use crate::ir::reexports::{
    BasicBlock, BlockId, Instruction, IrCmpOp, IrConst, Operand, Terminator, Value,
};

impl Lowerer {
    pub(super) fn lower_switch_stmt(&mut self, expr: &Expr, body: &Stmt) {
        // C99 6.8.4.2: Integer promotions are performed on the controlling expression.
        // Non-integer types (pointers, floats, etc.) are rejected by sema; this Ptr
        // arm is a defensive fallback to avoid crashes if sema is bypassed.
        //
        // The controlling value is consumed at a CONVERSION BOUNDARY (the
        // `Switch` terminator compares exactly `ty` bits), so its type must
        // describe the bits the lowered expression really produces.
        // `get_expr_type` reports the widened *storage* type: on LP64 an
        // integer literal is I64, so `x + 0` / `x * 1` / `x + 1` with
        // `int x` was reported as I64 while `lower_arithmetic_binop` computed
        // the sum as a 32-bit `addl`.  The dispatch chain then compared the
        // full 64-bit register (`cmpq $-1, %rdi`), whose upper half is
        // ABI-undefined for an `int` argument (SysV: only the low 32 bits of
        // a 32-bit parameter are meaningful) or zero after a 32-bit ALU op —
        // so `case -1:` never matched and `case 5:` matched garbage.  Found
        // by tests/stress (switch family, every seed, every -O level).
        // `value_ir_type` mirrors lower_arithmetic_binop's exact type
        // computation and is the documented query for such boundaries.
        // The switch case labels convert to the promoted C type of the
        // controlling expression (which for e.g. `switch (0)` is `int`,
        // even though an integer literal's IR value type on LP64 is `I64`).
        let raw_expr_ty = self.value_ir_type(expr);
        let c_ty = self
            .get_expr_ctype(expr)
            .map(|ct| IrType::from_ctype(&ct))
            .filter(|t| t.is_integer())
            .unwrap_or(raw_expr_ty);
        let switch_expr_ty = match c_ty {
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 => IrType::I32,
            IrType::Ptr => crate::common::types::target_int_ir_type(),
            _ => c_ty,
        };
        let val = self.lower_expr(expr);
        let val = if switch_expr_ty != raw_expr_ty {
            self.emit_implicit_cast(val, raw_expr_ty, switch_expr_ty)
        } else {
            val
        };

        // Store switch value in an alloca for dispatch chain reloading
        let switch_alloca = self.fresh_value();
        let switch_size = switch_expr_ty.size();
        self.emit(Instruction::Alloca {
            dest: switch_alloca,
            ty: switch_expr_ty,
            size: switch_size,
            align: 0,
            volatile: false,
            semantic_volatile: false,
        });
        self.emit(Instruction::Store {
            volatile: false,
            val,
            ptr: switch_alloca,
            ty: switch_expr_ty,
            seg_override: AddressSpace::Default,
        });

        let dispatch_label = self.fresh_label();
        let end_label = self.fresh_label();
        let body_label = self.fresh_label();

        // Push switch context
        self.func_mut().switch_stack.push(SwitchFrame {
            cases: Vec::new(),
            case_ranges: Vec::new(),
            covered: Default::default(),
            default_label: None,
            expr_type: switch_expr_ty,
        });
        let scope_depth = self.func().scope_stack.len();
        let names = std::mem::take(&mut self.func_mut().pending_loop_labels);
        self.func_mut()
            .break_labels
            .push((end_label, scope_depth, names));

        self.terminate(Terminator::Branch(dispatch_label));

        // Lower the body first; case/default stmts register their labels
        self.start_block(body_label);
        self.lower_substatement(body);
        self.terminate(Terminator::Branch(end_label));

        // Pop switch context and emit dispatch chain
        let switch_frame = self.func_mut().switch_stack.pop();
        self.func_mut().break_labels.pop();
        let cases = switch_frame
            .as_ref()
            .map(|f| f.cases.clone())
            .unwrap_or_default();
        let case_ranges = switch_frame
            .as_ref()
            .map(|f| f.case_ranges.clone())
            .unwrap_or_default();
        let default_label = switch_frame.as_ref().and_then(|f| f.default_label);

        let expr_type = switch_frame
            .as_ref()
            .map(|f| f.expr_type)
            .unwrap_or(IrType::I32);
        let fallback = default_label.unwrap_or(end_label);
        // Case bodies that are interchangeable share one block: the dispatch
        // table then points several case values at the same target (Clang's
        // shape for the 128-case alignment switch, whose cases differ only in
        // a canonicalised immediate).  Fallthrough chains are never merged
        // (see `switch_case_body_fingerprint`).
        let cases = self.dedup_switch_case_targets(cases);
        self.start_block(dispatch_label);
        self.emit_switch_dispatch(
            &val,
            switch_alloca,
            &cases,
            &case_ranges,
            fallback,
            expr_type,
        );
        self.start_block(end_label);
    }

    /// Redirect case values to shared body blocks where the bodies are
    /// interchangeable, preserving order and multiplicity of the case list.
    ///
    /// Two case targets merge when their fingerprints match: identical
    /// instructions and terminator modulo a renaming of the block's OWN
    /// destinations, with every outside value referenced at the same
    /// identity.  Alpha-equal bodies are interchangeable at ANY entry (the
    /// ICF argument): a dispatch hit and a fallthrough/`goto` into either
    /// copy observe the same computation from the same outside state and
    /// leave the same way, and per-entry allocas in the body re-use one slot
    /// across non-overlapping C lifetimes.  Fallthrough bodies end at the
    /// NEXT case's label block, so their terminators never match a `break`
    /// body and the shapes stay distinct.
    fn dedup_switch_case_targets(&self, cases: Vec<(i128, BlockId)>) -> Vec<(i128, BlockId)> {
        // Resolve labels by the block's own `label` field, NEVER by vec
        // position: `BlockId` values and `blocks[]` indices drift apart (the
        // lowering allocates labels ahead of block creation), and a
        // position-indexed lookup fingerprints the wrong block two entries
        // down the line and merges cases that return different values
        // (switch_lut_packed_bench: case 15 folded into case 11's body).
        let by_label: std::collections::HashMap<u32, &BasicBlock> =
            self.func().blocks.iter().map(|b| (b.label.0, b)).collect();
        let mut first_of: std::collections::HashMap<String, BlockId> = Default::default();
        let mut merged: Vec<(i128, BlockId)> = Vec::with_capacity(cases.len());
        for (value, label) in cases {
            let shared = match by_label
                .get(&label.0)
                .map(|blk| switch_case_body_fingerprint(blk))
            {
                Some(fp) => match first_of.get(&fp) {
                    Some(&first) => Some(first),
                    None => {
                        first_of.insert(fp, label);
                        None
                    }
                },
                None => None,
            };
            merged.push((value, shared.unwrap_or(label)));
        }
        merged
    }

    /// Emit the dispatch chain for a switch statement. For compile-time constant
    /// switch values, directly jumps to the matching case. Otherwise emits a
    /// chain of comparison branches.
    fn emit_switch_dispatch(
        &mut self,
        val: &Operand,
        switch_alloca: Value,
        cases: &[(i128, BlockId)],
        case_ranges: &[(i128, i128, BlockId)],
        fallback: BlockId,
        switch_ty: IrType,
    ) {
        let total_checks = cases.len() + case_ranges.len();
        let wide = matches!(switch_ty, IrType::I128 | IrType::U128);
        let is_unsigned = switch_ty.is_unsigned();

        // Constant folding: if switch expression is a compile-time constant,
        // jump directly to the matching case (avoids dead dispatch branches
        // with type-mismatched inline asm).
        if let Operand::Const(c) = val {
            let switch_int = if wide {
                c.to_i128()
            } else {
                self.const_to_i64(c).map(i128::from)
            };
            if let Some(switch_int) = switch_int {
                // Unsigned order at the switch type's width: a narrow value
                // is the sign extension of its i64 bits, so compare those.
                let unsigned_key = |v: i128| {
                    if wide {
                        v as u128
                    } else {
                        v as i64 as u64 as u128
                    }
                };
                let target = cases
                    .iter()
                    .find(|(cv, _)| *cv == switch_int)
                    .map(|(_, label)| *label)
                    .or_else(|| {
                        case_ranges
                            .iter()
                            .find(|(low, high, _)| {
                                if is_unsigned {
                                    let s = unsigned_key(switch_int);
                                    s >= unsigned_key(*low) && s <= unsigned_key(*high)
                                } else {
                                    switch_int >= *low && switch_int <= *high
                                }
                            })
                            .map(|(_, _, label)| *label)
                    })
                    .unwrap_or(fallback);
                self.terminate(Terminator::Branch(target));
                return;
            }
        }

        if total_checks == 0 {
            self.terminate(Terminator::Branch(fallback));
            return;
        }

        // The `Switch` terminator carries i64 case values, which a backend
        // matches against the low half of a 128-bit selector after checking
        // that the high half is the case's sign extension.  A 128-bit case
        // outside that set (2^64 - 1, 1 << 64, ...) is compared at full width
        // instead, one equality test per case: such switches are rare, and
        // GCC lowers them to compare chains as well.
        if wide && cases.iter().any(|&(v, _)| i128::from(v as i64) != v) {
            self.emit_wide_case_chain(switch_alloca, cases, case_ranges, fallback, switch_ty);
            return;
        }
        let cases: Vec<(i64, BlockId)> =
            cases.iter().map(|&(v, label)| (v as i64, label)).collect();
        let cases = cases.as_slice();

        // Use Switch terminator for non-range cases (enables jump table in backend).
        // Range cases still use the if-else chain since they can't be in a jump table.
        if !cases.is_empty() && case_ranges.is_empty() {
            // Load the switch value once and use Switch terminator
            let loaded = self.fresh_value();
            self.emit(Instruction::Load {
                volatile: false,
                dest: loaded,
                ptr: switch_alloca,
                ty: switch_ty,
                seg_override: AddressSpace::Default,
            });
            self.terminate(Terminator::Switch {
                val: Operand::Value(loaded),
                cases: cases.to_vec(),
                default: fallback,
                ty: switch_ty,
            });
            return;
        }

        // Mixed case: handle non-range cases with Switch if any, range cases with if-else.
        if !cases.is_empty() {
            // Switch terminator for the simple cases, with fallthrough to range checks
            let range_check_block = if !case_ranges.is_empty() {
                self.fresh_label()
            } else {
                fallback
            };
            let loaded = self.fresh_value();
            self.emit(Instruction::Load {
                volatile: false,
                dest: loaded,
                ptr: switch_alloca,
                ty: switch_ty,
                seg_override: AddressSpace::Default,
            });
            self.terminate(Terminator::Switch {
                val: Operand::Value(loaded),
                cases: cases.to_vec(),
                default: range_check_block,
                ty: switch_ty,
            });
            if !case_ranges.is_empty() {
                self.start_block(range_check_block);
            }
        }

        self.emit_case_range_checks(switch_alloca, case_ranges, fallback, switch_ty);
    }

    /// Full-width equality tests for a 128-bit switch whose case values the
    /// `Switch` terminator cannot carry, followed by the GNU range checks.
    fn emit_wide_case_chain(
        &mut self,
        switch_alloca: Value,
        cases: &[(i128, BlockId)],
        case_ranges: &[(i128, i128, BlockId)],
        fallback: BlockId,
        switch_ty: IrType,
    ) {
        let after_cases = if case_ranges.is_empty() {
            fallback
        } else {
            self.fresh_label()
        };
        for (ci, &(case_val, case_label)) in cases.iter().enumerate() {
            let loaded = self.fresh_value();
            self.emit(Instruction::Load {
                volatile: false,
                dest: loaded,
                ptr: switch_alloca,
                ty: switch_ty,
                seg_override: AddressSpace::Default,
            });
            let is_eq = self.emit_cmp_val(
                IrCmpOp::Eq,
                Operand::Value(loaded),
                Operand::Const(IrConst::I128(case_val)),
                switch_ty,
            );
            let next_check = if ci + 1 < cases.len() {
                self.fresh_label()
            } else {
                after_cases
            };
            self.terminate(Terminator::CondBranch {
                cond: Operand::Value(is_eq),
                true_label: case_label,
                false_label: next_check,
            });
            if next_check != fallback {
                self.start_block(next_check);
            }
        }
        self.emit_case_range_checks(switch_alloca, case_ranges, fallback, switch_ty);
    }

    /// GNU case ranges as `low <= val && val <= high` tests, in the switch
    /// type's signedness, each falling through to the next and the last to
    /// `fallback`.  The current block must be open unless there are none.
    fn emit_case_range_checks(
        &mut self,
        switch_alloca: Value,
        case_ranges: &[(i128, i128, BlockId)],
        fallback: BlockId,
        switch_ty: IrType,
    ) {
        // Emit range checks: val >= low && val <= high
        // Use unsigned comparisons when the switch expression type is unsigned
        let is_unsigned = switch_ty.is_unsigned();
        let ge_op = if is_unsigned {
            IrCmpOp::Uge
        } else {
            IrCmpOp::Sge
        };
        let le_op = if is_unsigned {
            IrCmpOp::Ule
        } else {
            IrCmpOp::Sle
        };
        let range_count = case_ranges.len();
        let make_case_const = |v: i128| -> IrConst {
            if matches!(switch_ty, IrType::I128 | IrType::U128) {
                IrConst::I128(v)
            } else {
                IrConst::from_i64(v as i64, switch_ty)
            }
        };
        for (ri, (low, high, range_label)) in case_ranges.iter().enumerate() {
            let loaded = self.fresh_value();
            self.emit(Instruction::Load {
                volatile: false,
                dest: loaded,
                ptr: switch_alloca,
                ty: switch_ty,
                seg_override: AddressSpace::Default,
            });
            let ge_result = self.emit_cmp_val(
                ge_op,
                Operand::Value(loaded),
                Operand::Const(make_case_const(*low)),
                switch_ty,
            );
            let le_result = self.emit_cmp_val(
                le_op,
                Operand::Value(loaded),
                Operand::Const(make_case_const(*high)),
                switch_ty,
            );
            let and_result = self.fresh_value();
            self.emit(Instruction::BinOp {
                dest: and_result,
                op: crate::ir::reexports::IrBinOp::And,
                lhs: Operand::Value(ge_result),
                rhs: Operand::Value(le_result),
                ty: IrType::I32,
            });

            let next_check = if ri + 1 < range_count {
                self.fresh_label()
            } else {
                fallback
            };
            self.terminate(Terminator::CondBranch {
                cond: Operand::Value(and_result),
                true_label: *range_label,
                false_label: next_check,
            });
            if ri + 1 < range_count {
                self.start_block(next_check);
            }
        }
    }

    /// Evaluate a case constant and convert it to the switch expression type.
    pub(super) fn eval_case_constant(&mut self, expr: &Expr) -> i128 {
        let switch_ty = self.func_mut().switch_stack.last().map(|f| f.expr_type);
        if matches!(switch_ty, Some(IrType::I128 | IrType::U128)) {
            // C11 6.8.4.2p5: the case constant is converted to the promoted
            // type of the controlling expression -- by value, not by carrier
            // bits.  `IrConst` carries no signedness (an `unsigned long`
            // 2^64 - 1 is `I64(-1)`), so the expression's own type decides
            // how its bits extend; re-extending from that width is the
            // identity on a correctly encoded constant either way.
            let wide = match self.eval_const_expr(expr) {
                Some(IrConst::I128(v)) => Some(v),
                Some(c) => c.to_i64().map(|v| match self.value_ir_type(expr) {
                    IrType::U8 => i128::from(v as u8),
                    IrType::U16 => i128::from(v as u16),
                    IrType::U32 => i128::from(v as u32),
                    IrType::U64 => i128::from(v as u64),
                    IrType::I8 => i128::from(v as i8),
                    IrType::I16 => i128::from(v as i16),
                    IrType::I32 => i128::from(v as i32),
                    _ => i128::from(v),
                }),
                None => None,
            };
            return wide.unwrap_or_else(|| {
                self.diagnostics.borrow_mut().error(
                    "case label does not reduce to an integer constant",
                    expr.span(),
                );
                0
            });
        }
        i128::from(self.eval_case_constant_narrow(expr))
    }

    /// A case constant for a switch type of at most 64 bits, truncated to it.
    fn eval_case_constant_narrow(&mut self, expr: &Expr) -> i64 {
        // A case label must be an integer constant expression (C11 6.8.4.2p3).
        // Folding a non-constant to 0 silently turns `case f(x):` into
        // `case 0:` — a different program, and one that can collide with a real
        // `case 0:` — which is exactly what GCC, Clang and ICX refuse to do
        // ("case label does not reduce to an integer constant"); measured
        // against all three.  Diagnose, then keep 0 so the enclosing switch
        // still lowers into well-formed IR.
        let constant = self
            .eval_const_expr(expr)
            .and_then(|c| self.const_to_i64(&c));
        let mut val = match constant {
            Some(val) => val,
            None => {
                self.diagnostics.borrow_mut().error(
                    "case label does not reduce to an integer constant",
                    expr.span(),
                );
                0
            }
        };
        if let Some(switch_ty) = self.func_mut().switch_stack.last().map(|f| &f.expr_type) {
            val = switch_ty.truncate_i64(val);
        }
        val
    }

    pub(super) fn lower_labeled_stmt(&mut self, labels: &[Label], body: &Stmt) {
        // A run of labels binds to ONE body statement (see `LabelRun`):
        // register every label's block in source order — exactly the block
        // chain the nested `Stmt::Case(Box::Stmt)` shape produced — then
        // lower the shared body once. The flat loop replaces a recursion as
        // deep as the label count: 100,000 `case` labels
        // (gcc.c-torture/compile/limits-caselabels.c) overflowed the stack
        // in the nested form and now lower in O(n) with O(1) stack.
        for label in labels {
            match label {
                Label::Case(expr, lspan) => self.lower_case_label(expr, *lspan),
                Label::CaseRange(low, high, lspan) => {
                    self.lower_case_range_label(low, high, *lspan)
                }
                Label::Default(lspan) => self.lower_default_label(*lspan),
                Label::Name(name, _) => self.lower_name_label(name),
            }
        }
        // C2y named loops: `break name` / `continue name` bind to the loop
        // only through `name:` labels that wrap it directly. A `case` (or
        // `default`) between a name and the loop severs the binding, so only
        // the run's trailing names count — the exact semantics of the
        // previous chain, where each `Stmt::Label` looked at its own body.
        if body.labels_loop_or_switch() {
            let first_non_name = labels.iter().rposition(|l| !matches!(l, Label::Name(..)));
            for label in labels.iter().skip(first_non_name.map_or(0, |i| i + 1)) {
                if let Label::Name(name, _) = label {
                    self.func_mut().pending_loop_labels.push(name.clone());
                }
            }
        } else {
            self.func_mut().pending_loop_labels.clear();
        }
        self.lower_stmt(body);
        self.func_mut().pending_loop_labels.clear();
    }

    /// Register one `case expr:` label's block in the current switch frame.
    /// No body is lowered here; `lower_labeled_stmt` lowers the run's shared
    /// body once after all labels are registered.
    pub(super) fn lower_case_label(&mut self, expr: &Expr, span: Span) {
        let case_val = self.eval_case_constant(expr);
        let label = self.fresh_label();
        // C11 6.8.4.2p3: no two case constants of one switch may have the
        // same value after conversion.  Accepting one silently picked
        // whichever label the dispatch tested first; GCC, Clang and ICX all
        // refuse the program.
        let duplicate = self
            .func()
            .switch_stack
            .last()
            .is_some_and(|frame| frame.overlaps(case_val, case_val));
        if duplicate {
            self.emit_error("duplicate case value", span);
        }
        if let Some(frame) = self.func_mut().switch_stack.last_mut() {
            frame.add_case(case_val, label);
        }
        // Fallthrough from previous case
        self.terminate(Terminator::Branch(label));
        self.start_block(label);
    }

    /// Register one GNU `case low ... high:` label's block (see
    /// `lower_case_label`).
    pub(super) fn lower_case_range_label(&mut self, low_expr: &Expr, high_expr: &Expr, span: Span) {
        let low_val = self.eval_case_constant(low_expr);
        let high_val = self.eval_case_constant(high_expr);
        let label = self.fresh_label();
        let (empty, overlapping) =
            self.func()
                .switch_stack
                .last()
                .map_or((false, false), |frame| {
                    (
                        frame.is_empty_range(low_val, high_val),
                        frame.overlaps(low_val, high_val),
                    )
                });
        if empty {
            // Matches nothing; GCC and Clang say so and drop the label.
            self.emit_warning("empty range specified", span);
        }
        if overlapping {
            self.emit_error("duplicate (or overlapping) case value", span);
        }
        if let Some(frame) = self.func_mut().switch_stack.last_mut() {
            frame.add_range(low_val, high_val, label);
        }
        self.terminate(Terminator::Branch(label));
        self.start_block(label);
    }

    /// Register the `default:` label's block (see `lower_case_label`).
    pub(super) fn lower_default_label(&mut self, span: Span) {
        let label = self.fresh_label();
        // C11 6.8.4.2p3: at most one default label per switch.  The second
        // one used to replace the first without a word.
        let repeated = self
            .func()
            .switch_stack
            .last()
            .is_some_and(|frame| frame.default_label.is_some());
        if repeated {
            self.emit_error("multiple default labels in one switch", span);
        }
        if let Some(frame) = self.func_mut().switch_stack.last_mut() {
            frame.default_label = Some(label);
        }
        self.terminate(Terminator::Branch(label));
        self.start_block(label);
    }
}

/// Canonical fingerprint of a single-block case body, shared by the
/// case-dedup above.  Destinations the block itself defines print as
/// `#o{k}` numbered by first appearance; every other value prints as
/// `#x{id}` with its absolute identity.  The disjoint namespaces are
/// load-bearing: printing both as `Value(n)` would read the same for
/// "outer value 2" and "the third own destination", and two bodies could
/// then fingerprint equal while computing different things (pinned by
/// `switch_case_body_fingerprint_tests::an_outer_value_is_never_read_as_a_renamed_destination`).
/// The terminator is part of the fingerprint with its target block IDs
/// intact, so `break`, `return`, `goto` and fallthrough ends each match only
/// their own shape: a fallthrough body ends at the NEXT case's block and
/// never matches a `break` body.
fn switch_case_body_fingerprint(blk: &BasicBlock) -> String {
    let mut own: std::collections::HashSet<u32> = Default::default();
    for inst in &blk.instructions {
        if let Some(d) = inst.dest() {
            own.insert(d.0);
        }
    }
    let mut ren: std::collections::HashMap<u32, u32> = Default::default();
    let norm = |s: &str, ren: &mut std::collections::HashMap<u32, u32>| {
        let mut out = String::with_capacity(s.len());
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if s[i..].starts_with("Value(") {
                let start = i + 6;
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b')' && end > start {
                    let id: u32 = s[start..end].parse().unwrap_or(u32::MAX);
                    if own.contains(&id) {
                        let n = ren.len() as u32;
                        let c = *ren.entry(id).or_insert(n);
                        out.push_str(&format!("#o{c}"));
                    } else {
                        out.push_str(&format!("#x{id}"));
                    }
                    i = end + 1;
                    continue;
                }
            }
            let ch_len = s[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&s[i..i + ch_len]);
            i += ch_len;
        }
        out
    };
    let mut fp = String::new();
    for inst in &blk.instructions {
        fp.push_str(&norm(&format!("{inst:?}"), &mut ren));
        fp.push('\n');
    }
    fp.push_str(&norm(&format!("{:?}", blk.terminator), &mut ren));
    fp
}

#[cfg(test)]
mod switch_case_body_fingerprint_tests {
    use super::*;

    fn copy(dest: u32, src: u32) -> Instruction {
        Instruction::Copy {
            dest: Value(dest),
            src: Operand::Value(Value(src)),
        }
    }

    fn body(instructions: Vec<Instruction>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(0),
            instructions,
            terminator,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    /// The positive case the dedup exists for: two case bodies computing the
    /// same thing from the same outer values, with fresh destinations.
    #[test]
    fn isomorphic_bodies_with_the_same_outer_values_match() {
        let a = body(
            vec![copy(0, 5), copy(1, 0)],
            Terminator::Return(Some(Operand::Value(Value(1)))),
        );
        let b = body(
            vec![copy(7, 5), copy(8, 7)],
            Terminator::Return(Some(Operand::Value(Value(8)))),
        );
        assert_eq!(
            switch_case_body_fingerprint(&a),
            switch_case_body_fingerprint(&b)
        );
    }

    /// The adversarial pair a plain `Value(n)` renaming would merge: block A's
    /// third destination canonically numbers to 2 while its last source is the
    /// OUTER value 2; block B's third destination also numbers to 2 and its
    /// last source is that OWN destination (a self-copy).  Identical text,
    /// different computations -- the disjoint `#o`/`#x` namespaces keep them
    /// apart.
    #[test]
    fn an_outer_value_is_never_read_as_a_renamed_destination() {
        let a = body(
            vec![copy(0, 5), copy(1, 5), copy(3, 2)],
            Terminator::Return(Some(Operand::Value(Value(3)))),
        );
        let b = body(
            vec![copy(7, 5), copy(8, 5), copy(9, 9)],
            Terminator::Return(Some(Operand::Value(Value(9)))),
        );
        assert_ne!(
            switch_case_body_fingerprint(&a),
            switch_case_body_fingerprint(&b),
            "an outer Value(2) must not fingerprint like a renamed own dest"
        );
    }

    /// Terminators pin the exit shape: different continuation blocks never
    /// merge (fallthrough vs break), and a constant difference is visible.
    #[test]
    fn exit_shape_and_constants_are_part_of_the_fingerprint() {
        let insts = || vec![copy(0, 5)];
        let a = body(insts(), Terminator::Branch(BlockId(2)));
        let b = body(insts(), Terminator::Branch(BlockId(3)));
        assert_ne!(
            switch_case_body_fingerprint(&a),
            switch_case_body_fingerprint(&b)
        );
        let c = body(
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I64(0)),
            }],
            Terminator::Return(None),
        );
        let d = body(
            vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I64(1)),
            }],
            Terminator::Return(None),
        );
        assert_ne!(
            switch_case_body_fingerprint(&c),
            switch_case_body_fingerprint(&d)
        );
    }

    /// The shared block itself is entered from several case values; an empty
    /// body (fallthrough-only case) still fingerprints as its bare terminator,
    /// and two empty bodies at the same end merge.
    #[test]
    fn bare_terminator_bodies_fingerprint_stably() {
        let a = body(Vec::new(), Terminator::Branch(BlockId(6)));
        let b = body(Vec::new(), Terminator::Branch(BlockId(6)));
        assert_eq!(
            switch_case_body_fingerprint(&a),
            switch_case_body_fingerprint(&b)
        );
    }
}
