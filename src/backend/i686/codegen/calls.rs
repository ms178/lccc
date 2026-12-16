//! I686Codegen: function call operations (cdecl calling convention).

use super::emit::I686Codegen;
use crate::backend::call_abi;
use crate::backend::generation::is_i128_type;
use crate::backend::narrow_copy::{NarrowCopy, eax_ferry, narrow_copy_plan, narrow_move_mnemonic};
use crate::backend::traits::ArchCodegen;
use crate::common::types::IrType;
use crate::emit;
use crate::ir::reexports::{Operand, Value};

/// A/B gate for push-based outgoing-argument staging: the presence of
/// `CCC_NO_PUSH_ARG_STAGING` restores the `subl $N,%esp` + store marshalling
/// verbatim (same presence-means-off convention as the other `CCC_NO_*`
/// switches). Cached once: consulted per call site.
fn push_arg_staging_disabled() -> bool {
    static GATE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GATE.get_or_init(|| std::env::var_os("CCC_NO_PUSH_ARG_STAGING").is_some())
}

impl I686Codegen {
    pub(super) fn call_abi_config_impl(&self) -> call_abi::CallAbiConfig {
        call_abi::CallAbiConfig {
            microsoft_x64: false,
            max_int_regs: self.regparm as usize,
            max_float_regs: 0,
            align_i128_pairs: false,
            f128_in_fp_regs: false,
            f128_in_gp_pairs: false,
            variadic_floats_in_gp: false,
            large_struct_by_ref: false,
            use_sysv_struct_classification: false,
            use_riscv_float_struct_classification: false,
            allow_struct_split_reg_stack: false,
            align_struct_pairs: false,
            even_pairs_for_unnamed_only: false,
            float_overflow_to_gp: false,
            sret_uses_dedicated_reg: false,
            gcc_regparm_mode: true,
            // GCC i386 cdecl never aligns stack args beyond the 4-byte slot
            // granularity (GCC 14.2 -m32 oracle: 3-int prefix + aligned(32)
            // struct -> arg offset 12, callee reads 4-granular via %ebp).
            // The caller packs 4-granular and va_arg walks 4-granular, so the
            // callee layout must agree — see CallAbiConfig::stack_arg_align_cap.
            stack_arg_align_cap: 4,
            vector_xmm_regs: 3,
            // The lowering decomposes Clang-convention ext vectors into
            // `[NoClass]`-tagged lanes only for this target.
            i386_ext_vector_lanes: true,
            homogeneous_fp_aggregates: false,
        }
    }

    /// Stack-argument alignment per the GCC i386 psABI (all offsets verified
    /// against the GCC 14.2/16.2 -m32 oracles):
    ///   * ordinary scalars and records pack at 4-byte slot granularity —
    ///     doubles (`f1(double,
    ///     int, double)`: c at offset 12), 12-byte x87 long double (`f3`),
    ///     8-byte-aligned structs (`f7(int, struct{double,double}, int)`: a at
    ///     offset 4) and even `aligned(16)` structs (`f8`: a at offset 4);
    ///   * Memory-passed GNU vectors are the other exception: their slots
    ///     use natural 16/32/64-byte alignment (including no-SSE v16), with
    ///     dynamic ESP realignment when the caller's incoming boundary is
    ///     insufficient.
    ///   * EXCEPT TFmode 16-byte carriers (__float128/_Decimal128), which are
    ///     16-byte aligned within the outgoing area (`f2(__float128, int,
    ///     __float128)`: b at offset 16; `f6(int, __float128, int)`: q at
    ///     offset 16 — libgcc's __addtf3 likewise reads its by-value TF args
    ///     at entry_esp+20/+36, i.e. after the hidden ret pointer plus
    ///     12 bytes of alignment pad).
    fn stack_arg_align(
        &self,
        i: usize,
        ac: &call_abi::CallArgClass,
        struct_arg_aligns: &[Option<usize>],
        struct_arg_classes: &[Vec<crate::common::types::EightbyteClass>],
        struct_arg_is_f128_sse: &[bool],
    ) -> usize {
        // A vector piece in an XMM register occupies no outgoing stack.
        if matches!(ac, call_abi::CallArgClass::StructXmmReg { .. }) {
            return 4;
        }
        let align = struct_arg_aligns.get(i).copied().flatten().unwrap_or(4);
        let classes = struct_arg_classes.get(i).map(Vec::as_slice).unwrap_or(&[]);
        if let Some(vector_align) =
            call_abi::i386_gnu_vector_stack_align(&self.call_abi_config_impl(), classes, align)
        {
            vector_align
        } else if struct_arg_is_f128_sse.get(i).copied().unwrap_or(false) && align >= 16 {
            16
        } else {
            4
        }
    }

    pub(super) fn emit_call_compute_stack_space_impl(
        &self,
        arg_classes: &[call_abi::CallArgClass],
        arg_types: &[IrType],
        struct_arg_aligns: &[Option<usize>],
        struct_arg_classes: &[Vec<crate::common::types::EightbyteClass>],
        struct_arg_is_f128_sse: &[bool],
    ) -> usize {
        let mut total = 0usize;
        let mut max_arg_align = 4usize;
        for (i, ac) in arg_classes.iter().enumerate() {
            let ty = if i < arg_types.len() {
                arg_types[i]
            } else {
                IrType::I32
            };
            let align = self.stack_arg_align(
                i,
                ac,
                struct_arg_aligns,
                struct_arg_classes,
                struct_arg_is_f128_sse,
            );
            max_arg_align = max_arg_align.max(align);
            total = (total + align - 1) & !(align - 1);
            match ac {
                call_abi::CallArgClass::Stack => total += Self::stack_scalar_arg_size(ty),
                call_abi::CallArgClass::F128Stack => total += 12,
                call_abi::CallArgClass::I128Stack => total += 16,
                call_abi::CallArgClass::StructByValStack { size } => total += (*size + 3) & !3,
                call_abi::CallArgClass::LargeStructStack { size } => total += (*size + 3) & !3,
                call_abi::CallArgClass::ZeroSizeSkip => {}
                call_abi::CallArgClass::IntReg { .. } => {} // regparm: in register, no stack space
                call_abi::CallArgClass::I64RegPair { .. } => {} // regparm: register pair
                call_abi::CallArgClass::StructByValReg { .. } => {} // regparm: struct in registers
                call_abi::CallArgClass::StructXmmReg { .. } => {} // i386 vector piece in %xmmN
                _ => total += 4,
            }
        }
        // The outgoing area only needs the strictest alignment of the stack
        // boundary the TU asked for and the widest per-argument alignment
        // (TFmode carriers: 16). The previous unconditional 16-byte rounding
        // ignored -mpreferred-stack-boundary: with the Linux boot's
        // `-mpreferred-stack-boundary=2` GCC rounds the same call site to 4,
        // so up to 12 bytes per stack-arg call site were dead flat-image
        // weight (GCC 16.2 -Os -m16 -mregparm=3 oracle: `subl $12,%esp` for a
        // 3-arg call, not `subl $16,%esp`).
        let area_align = self.stack_boundary.max(max_arg_align as i64) as usize;
        (total + area_align - 1) & !(area_align - 1)
    }

    pub(super) fn emit_call_f128_pre_convert_impl(
        &mut self,
        _args: &[Operand],
        _arg_classes: &[call_abi::CallArgClass],
        _arg_types: &[IrType],
        _stack_arg_space: usize,
    ) -> usize {
        0 // No F128 pre-conversion needed on i686
    }

    /// True when `ac`/`ty` is a scalar argument the push-staging path can
    /// marshal with one `pushl`: the 4-byte `Stack` scalars and the same
    /// classes the staging loop's fallback arm stores as one 4-byte word.
    /// Everything with sub-4-byte granularity, wide (8/12/16-byte) footprint,
    /// struct copies, register-param classes and zero-size skips is excluded.
    /// Bytes a scalar `Stack`-class argument occupies in the i386 argument
    /// area: two words for the pair scalars (`_Decimal64` included: the
    /// emitter stores 8 bytes, so sizing it as 4 under-allocated the area
    /// and shifted every later argument), one word for everything else.
    /// The single source of truth for sizing, staging and emission.
    pub(super) fn stack_scalar_arg_size(ty: IrType) -> usize {
        if super::emit::is_pair_scalar(ty) {
            8
        } else {
            4
        }
    }

    fn push_staging_class_ok(ac: &call_abi::CallArgClass, ty: IrType) -> bool {
        if ty.size() > 4 {
            return false;
        }
        !matches!(
            ac,
            call_abi::CallArgClass::ZeroSizeSkip
                | call_abi::CallArgClass::IntReg { .. }
                | call_abi::CallArgClass::I64RegPair { .. }
                | call_abi::CallArgClass::StructByValReg { .. }
                | call_abi::CallArgClass::F128Stack
                | call_abi::CallArgClass::I128Stack
                | call_abi::CallArgClass::StructByValStack { .. }
                | call_abi::CallArgClass::LargeStructStack { .. }
                | call_abi::CallArgClass::StructSplitRegStack { .. }
                | call_abi::CallArgClass::StructXmmReg { .. }
        )
    }

    pub(super) fn emit_call_stack_args_impl(
        &mut self,
        args: &[Operand],
        arg_classes: &[call_abi::CallArgClass],
        arg_types: &[IrType],
        stack_arg_space: usize,
        _fptr_spill: usize,
        _f128_temp_space: usize,
        struct_arg_aligns: &[Option<usize>],
        struct_arg_classes: &[Vec<crate::common::types::EightbyteClass>],
        struct_arg_is_f128_sse: &[bool],
    ) -> i64 {
        self.dyn_align_cleanup = false;
        let dyn_align_a = arg_classes
            .iter()
            .enumerate()
            .fold(4usize, |max_align, (i, ac)| {
                max_align.max(self.stack_arg_align(
                    i,
                    ac,
                    struct_arg_aligns,
                    struct_arg_classes,
                    struct_arg_is_f128_sse,
                ))
            });
        let dyn_align = dyn_align_a > 16;
        // generation/prologue pins these functions to an EBP frame: the
        // runtime delta cannot be represented by ESP-relative slot offsets.
        debug_assert!(!dyn_align || !self.omit_frame_pointer);
        if dyn_align {
            // GCC's >16-byte MEMORY argument rule needs an absolute stack
            // boundary, not merely padding relative to an arbitrary ESP.
            // Choose D so (R0 - D - 4 - AREA) == 0 mod A, save R0 in the
            // word above the argument area, then restore it after the call.
            // The outgoing area is already A-rounded by the sizing pass.
            let save_bytes = 4usize;
            let total = stack_arg_space + save_bytes;
            self.state.emit("    movl %esp, %ecx");
            // LEA computes the same padding with one fewer instruction than
            // copying ECX to EAX and subtracting; flags are not needed here.
            emit!(self.state, "    leal -{}(%esp), %eax", total);
            emit!(self.state, "    andl ${}, %eax", dyn_align_a - 1);
            self.state.emit("    subl %eax, %esp");
            self.state.emit("    subl $4, %esp");
            self.state.emit("    movl %ecx, (%esp)");
            emit!(self.state, "    subl ${}, %esp", stack_arg_space);
            self.esp_adjust += total as i64;
            self.dyn_align_cleanup = true;
            self.state.reg_cache.invalidate_all();
        } else if stack_arg_space > 0 {
            // GCC-style push staging: when every stack argument is a 4-byte
            // scalar and the outgoing area is exactly the pushed bytes (no
            // alignment pad, boundary <= 4), push the arguments right-to-left
            // instead of `subl $N,%esp` + per-arg `movl %eax, N(%esp)` stores.
            // A `pushl %eax` is 2 bytes in 16-bit mode vs 5-8 for the store,
            // the `subl` disappears, and the callee's ownership of its
            // incoming argument slots makes the layout ABI-identical (GCC
            // 16.2 -Os -m16 -mregparm=3 oracle: `pushl $30; pushl $20; call
            // f`). esp_adjust tracks each push, so every later operand load
            // sees the shifted frame exactly as the subl model would. The
            // caller-side `addl $N,%esp` cleanup in emit_call_cleanup_impl
            // stays byte-identical because the pushed total equals the old
            // area size.
            let pushable: Vec<(usize, usize)> = {
                let mut v = Vec::new();
                let mut stack_offset: usize = 0;
                for (i, ac) in arg_classes.iter().enumerate() {
                    let ty = arg_types.get(i).copied().unwrap_or(IrType::I32);
                    let align = self.stack_arg_align(
                        i,
                        ac,
                        struct_arg_aligns,
                        struct_arg_classes,
                        struct_arg_is_f128_sse,
                    );
                    stack_offset = (stack_offset + align - 1) & !(align - 1);
                    if Self::push_staging_class_ok(ac, ty) {
                        v.push((stack_offset, i));
                    }
                    stack_offset += match ac {
                        call_abi::CallArgClass::Stack => Self::stack_scalar_arg_size(ty),
                        call_abi::CallArgClass::F128Stack => 12,
                        call_abi::CallArgClass::I128Stack => 16,
                        call_abi::CallArgClass::StructByValStack { size }
                        | call_abi::CallArgClass::LargeStructStack { size } => (size + 3) & !3,
                        call_abi::CallArgClass::ZeroSizeSkip
                        | call_abi::CallArgClass::IntReg { .. }
                        | call_abi::CallArgClass::I64RegPair { .. }
                        | call_abi::CallArgClass::StructByValReg { .. }
                        | call_abi::CallArgClass::StructXmmReg { .. } => 0,
                        _ => 4,
                    };
                }
                v
            };
            if pushable.len() * 4 == stack_arg_space
                && self.stack_boundary <= 4
                && !push_arg_staging_disabled()
            {
                // Push right-to-left so slot 0 lands at the lowest address,
                // exactly the cdecl layout the callee expects.
                for &(_, i) in pushable.iter().rev() {
                    if let Operand::Const(c) = &args[i] {
                        // `const_stack_arg_imm` is the shared single source of
                        // truth for the 32-bit image of a constant argument;
                        // `pushl $imm` stores the same four bytes the store
                        // path would, and GAS picks the imm8 `6a` encoding
                        // whenever the value fits.
                        let imm = super::emit::const_stack_arg_imm(c);
                        emit!(self.state, "    pushl ${}", imm);
                        self.esp_adjust += 4;
                        continue;
                    }
                    self.operand_to_eax(&args[i]);
                    self.state.emit("    pushl %eax");
                    self.esp_adjust += 4;
                }
                return stack_arg_space as i64;
            }
            emit!(self.state, "    subl ${}, %esp", stack_arg_space);
            self.esp_adjust += stack_arg_space as i64;
        }

        let mut stack_offset: usize = 0;
        for (i, ac) in arg_classes.iter().enumerate() {
            // GCC i386: TFmode 16-byte carriers are 16-byte aligned in the
            // outgoing area; everything else packs at slot granularity.
            let align = self.stack_arg_align(
                i,
                ac,
                struct_arg_aligns,
                struct_arg_classes,
                struct_arg_is_f128_sse,
            );
            stack_offset = (stack_offset + align - 1) & !(align - 1);
            match ac {
                call_abi::CallArgClass::I128Stack => {
                    self.emit_call_i128_stack_arg(&args[i], stack_offset);
                    stack_offset += 16;
                }
                call_abi::CallArgClass::F128Stack => {
                    self.emit_call_f128_stack_arg(&args[i], stack_offset);
                    stack_offset += 12;
                }
                call_abi::CallArgClass::StructByValStack { size: 16 }
                    if call_abi::is_scalar_f128_sse_arg(arg_types, struct_arg_is_f128_sse, i) =>
                {
                    self.emit_call_f128_sse_stack_arg(&args[i], stack_offset);
                    stack_offset += 16;
                }
                call_abi::CallArgClass::StructByValStack { size }
                | call_abi::CallArgClass::LargeStructStack { size } => {
                    let sz = *size;
                    self.emit_call_struct_stack_arg(&args[i], stack_offset, sz);
                    stack_offset += (sz + 3) & !3;
                }
                call_abi::CallArgClass::Stack => {
                    let ty = arg_types[i];
                    if super::emit::is_pair_scalar(ty) {
                        self.emit_call_8byte_stack_arg(&args[i], stack_offset);
                        stack_offset += Self::stack_scalar_arg_size(ty);
                    } else {
                        // A constant argument is stored directly; only operands
                        // that genuinely need `%eax` take the two-instruction
                        // path (see store_const_to_stack_arg).
                        if !self.store_const_to_stack_arg(&args[i], stack_offset) {
                            self.operand_to_eax(&args[i]);
                            emit!(self.state, "    movl %eax, {}(%esp)", stack_offset);
                        }
                        stack_offset += 4;
                    }
                }
                call_abi::CallArgClass::ZeroSizeSkip => {}
                call_abi::CallArgClass::IntReg { .. } => {} // regparm: handled in emit_call_reg_args
                call_abi::CallArgClass::I64RegPair { .. } => {} // regparm: register pair
                call_abi::CallArgClass::StructByValReg { .. } => {} // regparm: struct in registers
                call_abi::CallArgClass::StructXmmReg { .. } => {} // loaded in emit_call_reg_args
                _ => {
                    if !self.store_const_to_stack_arg(&args[i], stack_offset) {
                        self.operand_to_eax(&args[i]);
                        emit!(self.state, "    movl %eax, {}(%esp)", stack_offset);
                    }
                    stack_offset += 4;
                }
            }
        }

        stack_arg_space as i64
    }

    pub(super) fn emit_call_reg_args_impl(
        &mut self,
        args: &[Operand],
        arg_classes: &[call_abi::CallArgClass],
        _arg_types: &[IrType],
        _total_sp_adjust: i64,
        _f128_temp_space: usize,
        _stack_arg_space: usize,
        _struct_arg_fp_agg_classes: &[Option<crate::common::types::FpAggClass>],
    ) {
        // i386 vector pieces: the operand is the address of the piece's 16
        // bytes. They load first, through %eax, because the regparm moves
        // below also stage through %eax and must be the last writers of the
        // GP argument registers; nothing after this point touches an XMM
        // register before the call.
        for (i, ac) in arg_classes.iter().enumerate() {
            if let call_abi::CallArgClass::StructXmmReg { reg_idx, size } = ac {
                self.operand_to_eax(&args[i]);
                let (instruction, register) = match size {
                    16 => ("movups", format!("xmm{reg_idx}")),
                    32 => ("vmovups", format!("ymm{reg_idx}")),
                    64 => ("vmovups", format!("zmm{reg_idx}")),
                    _ => unreachable!("invalid native vector argument width"),
                };
                emit!(self.state, "    {} (%eax), %{}", instruction, register);
            }
        }
        if self.current_call_regparm == 0 {
            return; // cdecl: no register args
        }
        self.current_call_arg_regs = arg_classes.iter().fold(0, |taken, class| {
            let (first, count) = match class {
                call_abi::CallArgClass::IntReg { reg_idx } => (*reg_idx, 1),
                call_abi::CallArgClass::I64RegPair { base_reg_idx } => (*base_reg_idx, 2),
                call_abi::CallArgClass::StructByValReg { base_reg_idx, size } => {
                    (*base_reg_idx, size.div_ceil(4))
                }
                _ => return taken,
            };
            (first..first + count).fold(taken, |taken, register| taken | (1 << register.min(7)))
        });
        // regparm register order: EAX (reg_idx 0), EDX (reg_idx 1), ECX (reg_idx 2).
        //
        // Args are emitted in DESCENDING base-register order so that %eax —
        // the staging register for operand_to_eax and the pointer register
        // for register-struct copies — is written by the very last move.
        // Register targets are disjoint across args, so descending order
        // guarantees no arg's staging clobbers an already-loaded target.
        let regparm_regs: &[&str] = &["%eax", "%edx", "%ecx"];
        let mut items: Vec<(usize, usize)> = Vec::new(); // (base_reg_idx, arg_idx)
        for (i, ac) in arg_classes.iter().enumerate() {
            match ac {
                call_abi::CallArgClass::IntReg { reg_idx } if *reg_idx < 3 => {
                    items.push((*reg_idx, i))
                }
                call_abi::CallArgClass::I64RegPair { base_reg_idx }
                    if *base_reg_idx + 1 < 3 + 1 =>
                {
                    items.push((*base_reg_idx, i))
                }
                call_abi::CallArgClass::StructByValReg { base_reg_idx, .. } => {
                    items.push((*base_reg_idx, i))
                }
                _ => {}
            }
        }
        items.sort_by(|a, b| b.0.cmp(&a.0));
        for &(_base, arg_i) in &items {
            match &arg_classes[arg_i] {
                call_abi::CallArgClass::IntReg { reg_idx } => {
                    let dest_reg = regparm_regs[*reg_idx];
                    self.operand_to_eax(&args[arg_i]);
                    if dest_reg != "%eax" {
                        emit!(self.state, "    movl %eax, {}", dest_reg);
                        self.state.reg_cache.invalidate_acc();
                    }
                }
                call_abi::CallArgClass::I64RegPair { base_reg_idx } => {
                    let lo = regparm_regs[*base_reg_idx];
                    let hi = regparm_regs[*base_reg_idx + 1];
                    match &args[arg_i] {
                        Operand::Const(c) => {
                            let v = c.to_i64().unwrap_or(0);
                            emit!(self.state, "    movl ${}, {}", (v & 0xFFFF_FFFF) as i32, lo);
                            emit!(
                                self.state,
                                "    movl ${}, {}",
                                ((v as u64) >> 32) as i32,
                                hi
                            );
                        }
                        Operand::Value(v) => {
                            if let Some(slot) = self.state.get_slot(v.0) {
                                // Direct mem->reg loads: no staging, order-safe.
                                let sr0 = self.slot_ref(slot);
                                let sr4 = self.slot_ref_offset(slot, 4);
                                emit!(self.state, "    movl {}, {}", sr4, hi);
                                emit!(self.state, "    movl {}, {}", sr0, lo);
                            } else {
                                // Wide values are always slotted on i686, but stay
                                // defensive: acc-pair produces eax(lo):edx(hi).
                                self.emit_load_acc_pair(&args[arg_i]);
                                if *base_reg_idx == 1 {
                                    self.state.emit("    movl %edx, %ecx");
                                    self.state.emit("    movl %eax, %edx");
                                }
                            }
                        }
                    }
                    self.state.reg_cache.invalidate_acc();
                }
                call_abi::CallArgClass::StructByValReg { base_reg_idx, size } => {
                    let words = size.div_ceil(4);
                    if let Operand::Value(v) = &args[arg_i] {
                        if self.state.is_alloca(v.0) {
                            if let Some(slot) = self.state.get_slot(v.0) {
                                // Direct slot-word -> reg loads (full-word reads:
                                // slots are 4-byte rounded, GCC reads word_mode
                                // chunks here too).
                                for k in (0..words).rev() {
                                    let sr = self.slot_ref_offset(slot, (k * 4) as i64);
                                    emit!(
                                        self.state,
                                        "    movl {}, {}",
                                        sr,
                                        regparm_regs[base_reg_idx + k]
                                    );
                                }
                            }
                        } else {
                            // Pointer to struct data: pointer staged in %eax;
                            // descending word order means an %eax target (only
                            // possible at word 0 when base==0) is written last.
                            self.operand_to_eax(&args[arg_i]);
                            for k in (0..words).rev() {
                                let off = (k * 4) as i64;
                                let defined = (*size as i64 - off).min(4);
                                debug_assert!(
                                    defined >= 1,
                                    "a rounded word always holds at least one defined byte"
                                );
                                if defined >= 4 {
                                    emit!(
                                        self.state,
                                        "    movl {}(%eax), {}",
                                        off,
                                        regparm_regs[base_reg_idx + k]
                                    );
                                    continue;
                                }
                                // regparm rounds an aggregate up to whole words, and
                                // the last word can hold as few as one defined byte.
                                // Loading it with `movl` reads up to 3 bytes past the
                                // C object: measured on -m32, sizes 1, 7, 9 and 15
                                // faulted as the caller while 8 and 16 did not -- the
                                // exact profile of word rounding, with the fixture's
                                // aggregate placed flush against a PROT_NONE page.
                                // Padding above the object is unspecified in the
                                // register, so the fix is to stop reading, not to zero
                                // what was never defined.  Staging goes through a
                                // transient word of our own stack because %eax is the
                                // only free GP here: every other one may already hold a
                                // staged argument.  The pointer is parked and restored
                                // so the descending order above (an %eax destination
                                // must be written last) still holds.
                                emit!(self.state, "    subl $8, %esp");
                                emit!(self.state, "    movl %eax, 4(%esp)");
                                for NarrowCopy { offset, width } in
                                    narrow_copy_plan(defined as usize, 2)
                                {
                                    let mn = narrow_move_mnemonic(width);
                                    let ferry = eax_ferry(width);
                                    emit!(self.state, "    movl 4(%esp), %eax");
                                    self.state.emit_fmt(format_args!(
                                        "    {mn} {}(%eax), {ferry}",
                                        off + offset as i64
                                    ));
                                    self.state.emit_fmt(format_args!(
                                        "    {mn} {ferry}, {}(%esp)",
                                        offset as i64
                                    ));
                                }
                                // `%eax` is both the ferry and, at word 0, a legal
                                // destination: `regparm_regs[0]` is `%eax`, and word 0
                                // is the last iteration of the descending loop.  The
                                // parked pointer must therefore be restored only when
                                // the destination is some other register -- writing
                                // `%eax` and then re-loading it from the frame puts the
                                // source *address* where the argument belongs, which
                                // is a silent miscompile of every 1-3 byte aggregate
                                // passed in the first regparm register (the value the
                                // callee sees is whatever the frame held, so it varies
                                // with -O level and with ASLR: measured as 200, 88 and
                                // 120 for one configuration across runs).  Skipping the
                                // restore is safe rather than merely lucky: the loop is
                                // over, `invalidate_acc` below tells the cache %eax is
                                // clobbered, and the next aggregate argument re-parks
                                // its own pointer via `operand_to_eax`.
                                let dest = regparm_regs[base_reg_idx + k];
                                if dest == "%eax" {
                                    emit!(self.state, "    movl (%esp), %eax");
                                } else {
                                    emit!(self.state, "    movl (%esp), {}", dest);
                                    // Still mid-loop: the next word's ferry loads read
                                    // the parked pointer back.
                                    emit!(self.state, "    movl 4(%esp), %eax");
                                }
                                emit!(self.state, "    addl $8, %esp");
                            }
                        }
                    }
                    self.state.reg_cache.invalidate_acc();
                }
                _ => {}
            }
        }
    }

    pub(super) fn emit_call_instruction_impl(
        &mut self,
        direct_name: Option<&str>,
        func_ptr: Option<&Operand>,
        indirect: bool,
        _stack_arg_space: usize,
    ) {
        // x87 registers are caller-saved: drop any cached st(0) copy first.
        self.flush_x87_pending_copy();
        if self.pending_static_chain {
            // The chain travels in %ecx.
            self.current_call_arg_regs |= 0b100;
        }
        self.emit_pending_static_chain("ecx");
        self.emit_call_text(direct_name, func_ptr, indirect);
        self.emit_upper_state_marker();
    }

    /// Whether `-mindirect-branch=` asks for a thunk.  `x86_late_text`
    /// puts one in the place of every indirect call and jump this back end
    /// writes; what is asked of the code here is that the target is in a
    /// register when it gets there, which is `-mindirect-branch-register`
    /// (a kernel has a thunk for each register and none for a target in
    /// memory) and what GCC does whenever it has a register to spare.
    pub(super) fn branches_through_thunks(&self) -> bool {
        self.state.indirect_branch_thunk || self.state.indirect_branch_thunk_inline
    }

    /// The GOT entry of `name` as an operand.
    pub(super) fn got_entry_of(&self, name: &str) -> String {
        let symbol = name.split('@').next().unwrap_or(name);
        if self.state.pic_mode {
            format!("{symbol}@GOT(%ebx)")
        } else {
            format!("{symbol}@GOT")
        }
    }

    /// A register for the target of the call being emitted, written by
    /// nothing between here and the `call`: one of `%ecx`, `%edx`, `%eax`
    /// that carries no argument (they are dead at a call otherwise), or
    /// the register the function keeps free for this
    /// (`reserve_call_target_scratch`).  `None` where the arguments take
    /// all three and the function could reserve none.
    fn call_target_register(&self) -> Option<&'static str> {
        [(0b100, "ecx"), (0b010, "edx"), (0b001, "eax")]
            .into_iter()
            .find(|(bit, _)| self.current_call_arg_regs & bit == 0)
            .map(|(_, name)| name)
            .or(self.call_target_scratch.map(super::emit::phys_reg_name))
    }

    /// `movl SOURCE, %REGISTER` for a call's target.
    fn load_call_target(&mut self, source: std::fmt::Arguments<'_>, register: &str) {
        emit!(self.state, "    movl {}, %{}", source, register);
        if register == "eax" {
            self.state.reg_cache.invalidate_acc();
        }
    }

    /// Whether the arguments of the call `info` may take `%eax`, `%edx`
    /// and `%ecx` together, judged from the call alone: the frame is laid
    /// out before any call is classified.  Never `false` for a call that
    /// does (an aggregate is counted as all three, an eight-byte scalar as
    /// two); `true` for some that do not, which costs their function a
    /// register it did not need to keep free.
    pub(super) fn call_may_fill_the_argument_registers(
        &self,
        info: &crate::ir::reexports::CallInfo,
    ) -> bool {
        if info.is_fastcall || info.regparm.unwrap_or(self.base_regparm) < 3 {
            return false;
        }
        let words: usize = info
            .args
            .iter()
            .enumerate()
            .map(|(at, _)| {
                if info.struct_arg_sizes.get(at).is_some_and(Option::is_some) {
                    return 3;
                }
                match info.arg_types.get(at) {
                    Some(ty) if ty.size() <= 4 => 1,
                    Some(ty) if ty.size() <= 8 => 2,
                    _ => 3,
                }
            })
            .sum();
        words >= 3
    }

    /// Whether the `vzeroupper` placement runs over this module
    /// (`x86_vzeroupper`): AVX is on, and `-mno-vzeroupper` was not given.
    pub(super) fn places_vzeroupper(&self) -> bool {
        self.avx_enabled && self.vzeroupper
    }

    /// What the call just written does to the upper halves of the vector
    /// registers, for the `vzeroupper` placement: whether it passes a
    /// `%ymm`/`%zmm` argument (no `vzeroupper` may stand in front of it) and
    /// whether it returns a value in `%ymm0`/`%zmm0` (the state is in use
    /// behind it).  IA-32 has no other marker behind a call, so this line is
    /// also what tells the placement that the call is one under the ABI --
    /// the PC thunk and the helpers called by name keep the registers a
    /// `vzeroupper` in front of them would destroy.  The placement takes the
    /// line out again: the peephole reads adjacent lines.
    pub(super) fn emit_upper_state_marker(&mut self) {
        if self.places_vzeroupper() {
            self.state
                .emit(&crate::backend::x86_vzeroupper::call_marker(
                    self.state.call_passes_wide_vector,
                    self.state.call_returns_wide_vector,
                ));
        }
    }

    /// The `call` itself, in the spelling the target of it asks for.
    fn emit_call_text(
        &mut self,
        direct_name: Option<&str>,
        func_ptr: Option<&Operand>,
        indirect: bool,
    ) {
        if let Some(name) = direct_name {
            if self.state.needs_got_call(name) {
                let entry = self.got_entry_of(name);
                match self.call_target_register() {
                    Some(register) if self.branches_through_thunks() => {
                        self.load_call_target(format_args!("{entry}"), register);
                        emit!(self.state, "    call *%{}", register);
                    }
                    // No register: `x86_late_text` pushes the entry for
                    // the thunk that takes its target from the stack.
                    _ => emit!(self.state, "    call *{}", entry),
                }
            } else if self.state.needs_plt(name) {
                emit!(self.state, "    call {}@PLT", name);
            } else {
                emit!(self.state, "    call {}", name);
            }
        } else if indirect {
            if let Some(fptr) = func_ptr {
                if self.current_call_regparm > 0 {
                    // Under regparm, %eax/%edx/%ecx carry arguments — staging
                    // the target in %eax would destroy arg 0.
                    //
                    // A constant target has no home to call through, and
                    // under `-mindirect-branch=thunk*` the target is to be
                    // in a register: it is loaded into one the arguments
                    // left free.
                    //
                    // (`call *$4096` was written for the constant, which
                    // is no instruction: `((fn_t)0x1000)(a, b, c)` with a
                    // `regparm` type did not assemble.)
                    let constant = match fptr {
                        Operand::Const(c) => c.to_i64(),
                        Operand::Value(_) => None,
                    };
                    if constant.is_some() || self.branches_through_thunks() {
                        let home = match fptr {
                            Operand::Value(v) if !self.reg_assignments.contains_key(&v.0) => self
                                .state
                                .get_slot(v.0)
                                .filter(|_| !self.state.is_alloca(v.0))
                                .map(|slot| self.slot_ref(slot)),
                            _ => None,
                        };
                        let source = constant.map(|v| format!("${v}")).or(home);
                        if let (Some(source), Some(register)) =
                            (source, self.call_target_register())
                        {
                            self.load_call_target(format_args!("{source}"), register);
                            emit!(self.state, "    call *%{}", register);
                            return;
                        }
                    }
                    if constant.is_some() {
                        self.state.report_error(
                            crate::common::source::Span::dummy(),
                            "sorry, unimplemented: a call of a constant address whose arguments \
                             take every call-clobbered register, in a function that cannot keep \
                             another register free (it leaves by '__builtin_longjmp' or a \
                             non-local goto)",
                        );
                        return;
                    }
                    // Call through the value's home directly (register or
                    // stack slot); i686 values always have one or the other.
                    if let Operand::Value(v) = fptr {
                        if let Some(&phys) = self.reg_assignments.get(&v.0) {
                            emit!(
                                self.state,
                                "    call *%{}",
                                super::emit::require_gp_home(phys)
                            );
                            return;
                        }
                        if let Some(slot) = self.state.get_slot(v.0) {
                            let sr = self.slot_ref(slot);
                            emit!(self.state, "    call *{}", sr);
                            return;
                        }
                    }
                }
                self.operand_to_eax(fptr);
            }
            self.state.emit("    call *%eax");
        }
    }

    pub(super) fn emit_call_cleanup_impl(
        &mut self,
        stack_arg_space: usize,
        _f128_temp_space: usize,
        _indirect: bool,
    ) {
        if self.dyn_align_cleanup {
            self.dyn_align_cleanup = false;
            // The callee may have popped an sret word; the caller passes the
            // remaining effective area here, so this lands on the save word.
            if stack_arg_space > 0 {
                emit!(self.state, "    addl ${}, %esp", stack_arg_space);
            }
            // MOV computes the memory address before writing ESP, preserving
            // every possible return register (including ECX for GP3 vectors).
            self.state.emit("    movl (%esp), %esp");
            self.esp_adjust -= (stack_arg_space + 4) as i64;
            return;
        }
        if stack_arg_space > 0 {
            emit!(self.state, "    addl ${}, %esp", stack_arg_space);
            self.esp_adjust -= stack_arg_space as i64;
        }
    }

    pub(super) fn emit_call_store_vector_return_impl(
        &mut self,
        buffer: &Operand,
        bytes: usize,
        dest: Option<&Value>,
    ) {
        // The call clobbered EAX, including a previously cached buffer
        // address (particularly after an indirect call).
        self.state.reg_cache.invalidate_all();
        self.operand_to_eax(buffer);
        let register = match bytes {
            32 => "ymm0",
            64 => "zmm0",
            _ => unreachable!("invalid wide vector return width"),
        };
        emit!(self.state, "    vmovups %{}, (%eax)", register);
        self.state.invalidate_vec_peephole();
        if let Some(dest) = dest {
            self.store_eax_to(dest);
        }
    }

    pub(super) fn emit_call_store_result_impl(&mut self, dest: &Value, return_type: IrType) {
        if return_type == IrType::Void {
            return;
        }
        if return_type == IrType::I64 || return_type == IrType::U64 || return_type == IrType::D64 {
            if let Some(slot) = self.state.get_slot(dest.0) {
                let sr0 = self.slot_ref(slot);
                let sr4 = self.slot_ref_offset(slot, 4);
                emit!(self.state, "    movl %eax, {}", sr0);
                emit!(self.state, "    movl %edx, {}", sr4);
            }
            self.state.reg_cache.invalidate_acc();
        } else if is_i128_type(return_type) {
            self.emit_call_store_i128_result(dest);
        } else if return_type.is_long_double() {
            self.emit_call_store_f128_result(dest);
        } else if return_type == IrType::F32 {
            self.emit_call_move_f32_to_acc();
            self.emit_store_result(dest);
        } else if return_type == IrType::F64 {
            self.emit_f64_store_from_x87(dest);
            self.state.reg_cache.invalidate_acc();
        } else {
            self.emit_store_result(dest);
        }
    }

    pub(super) fn emit_call_store_i128_result_impl(&mut self, dest: &Value) {
        if let Some(slot) = self.state.get_slot(dest.0) {
            let sr0 = self.slot_ref(slot);
            let sr4 = self.slot_ref_offset(slot, 4);
            emit!(self.state, "    movl %eax, {}", sr0);
            emit!(self.state, "    movl %edx, {}", sr4);
        }
    }

    /// Store ECX and a deterministic padding word for a three-word i686
    /// integer ExtVector result. The first two words are stored by the regular
    /// I128 call-result path above.
    pub(super) fn emit_call_store_i686_ext_vector_gp3_result_impl(&mut self, dest: &Value) {
        if let Some(slot) = self.state.get_slot(dest.0) {
            let sr8 = self.slot_ref_offset(slot, 8);
            let sr12 = self.slot_ref_offset(slot, 12);
            emit!(self.state, "    movl %ecx, {}", sr8);
            emit!(self.state, "    movl $0, {}", sr12);
        }
    }

    /// Store a 16-byte i386 vector piece returned in %xmm0 over the I128
    /// result slot (the regular I128 store above wrote EAX:EDX there).
    pub(super) fn emit_call_store_i686_xmm_result_impl(&mut self, dest: &Value) {
        if let Some(slot) = self.state.get_slot(dest.0) {
            let sr = self.slot_ref(slot);
            emit!(self.state, "    movups %xmm0, {}", sr);
        }
    }

    pub(super) fn emit_call_store_f128_result_impl(&mut self, dest: &Value) {
        // The callee returns the F128 value on st(0); the caller must pop
        // it in every case, or the entry leaks into subsequent code (the
        // x87 stack wraps after eight stray pushes). With a slot the
        // store-and-pop `fstpt` does both; without one the result is dead
        // and a bare pop balances the stack.
        if let Some(slot) = self.state.get_slot(dest.0) {
            let sr = self.slot_ref(slot);
            emit!(self.state, "    fstpt {}", sr);
            self.state.f128_direct_slots.insert(dest.0);
        } else {
            self.state.emit("    fstp %st(0)");
        }
    }

    pub(super) fn emit_call_move_f32_to_acc_impl(&mut self) {
        self.state.emit("    subl $4, %esp");
        self.state.emit("    fstps (%esp)");
        self.state.emit("    movl (%esp), %eax");
        self.state.emit("    addl $4, %esp");
    }

    pub(super) fn emit_call_move_f64_to_acc_impl(&mut self) {
        self.state.emit("    subl $8, %esp");
        self.state.emit("    fstpl (%esp)");
        self.state.emit("    movl (%esp), %eax");
        self.state.emit("    addl $8, %esp");
    }
}
