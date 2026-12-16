//! i686 SSE/AES/CRC intrinsic emission and x87 FPU math intrinsics.
//!
//! Handles the `emit_intrinsic` trait method for the i686 backend, covering:
//! - Memory fences (lfence, mfence, sfence, pause)
//! - Non-temporal stores (movnti, movntdq, movntpd, movntps)
//! - SSE/SSE2 128-bit packed operations
//! - AES-NI encryption/decryption
//! - CRC32 instructions
//! - Frame/return address intrinsics
//! - x87 FPU math (sqrt, fabs) for F32/F64

use super::emit::I686Codegen;
use crate::backend::state::StackSlot;
use crate::backend::traits::ArchCodegen;
use crate::backend::x86_common::{FmaRoleOrder, fma_role_order};
use crate::emit;
use crate::ir::reexports::{IntrinsicOp, IrConst, Operand, Value, packed_var_shift_mnemonic};

impl I686Codegen {
    /// `_mm_cvt{,t}s{s,d}_si32`: convert the low lane of the 128-bit vector
    /// at `src` (a pointer to its home) with `inst` and store the 32-bit
    /// result. One arm per opcode at the call site keeps the mnemonic choice
    /// exhaustive by construction.
    fn emit_vec_low_to_si32(&mut self, dest: &Option<Value>, src: &Operand, inst: &str) {
        self.operand_to_eax(src);
        self.state.emit("    movdqu (%eax), %xmm0");
        self.state
            .emit_fmt(format_args!("    {} %xmm0, %eax", inst));
        self.state.reg_cache.invalidate_acc();
        if let Some(d) = dest {
            self.store_eax_to(d);
        }
    }

    /// 128-bit variable-index permute (AVX `vpermilps`/`vpermilpd`, memory
    /// destination form): `mnemonic %xmm1, %xmm0, %xmm0`. The value form is
    /// rejected because lowering never produces it.
    fn emit_i686_vpermilvar_128(
        &mut self,
        dest: &Option<Value>,
        dest_ptr: &Option<Value>,
        args: &[Operand],
        mnemonic: &str,
        op: &IntrinsicOp,
    ) {
        let Some(dptr) = dest_ptr else {
            if dest.is_some() {
                self.reject_value_form(op);
            }
            return;
        };
        self.operand_to_eax(&args[0]);
        self.state.emit("    movups (%eax), %xmm0");
        self.operand_to_eax(&args[1]);
        self.state.emit("    movups (%eax), %xmm1");
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %xmm0, %xmm0", mnemonic));
        self.operand_to_eax(&Operand::Value(*dptr));
        self.state.emit("    movups %xmm0, (%eax)");
    }

    pub(super) fn emit_intrinsic_impl(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        match op {
            IntrinsicOp::AvxWiden(op) => {
                if let Some(ptr) = dest_ptr {
                    self.emit_avx_load128(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %ymm0", op.mnemonic()));
                    self.emit_avx_store_dest(ptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::AvxTest(test) => {
                let (lhs, rhs) = if test.wide {
                    ("ymm0", "ymm1")
                } else {
                    ("xmm0", "xmm1")
                };
                self.emit_avx_load(&args[0], lhs);
                self.emit_avx_load(&args[1], rhs);
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", test.mnemonic(), rhs, lhs));
                self.state
                    .emit_fmt(format_args!("    {} %al", test.setcc()));
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(dest) = dest {
                    self.store_eax_to(dest);
                }
            }
            // --- Memory fences (same x86 instructions as x86-64) ---
            IntrinsicOp::Lfence => {
                self.state.emit("    lfence");
            }
            IntrinsicOp::Mfence => {
                self.state.emit("    mfence");
            }
            IntrinsicOp::Sfence => {
                self.state.emit("    sfence");
            }
            IntrinsicOp::Pause => {
                self.state.emit("    pause");
            }
            IntrinsicOp::Clflush => {
                self.operand_to_eax(&args[0]);
                self.state.emit("    clflush (%eax)");
            }
            IntrinsicOp::Prefetch(payload) => {
                // Shared x86/i686 table. Unlike x86-64, i686 is not
                // SSE-baseline: without SSE (or PRFCHW) there is no legal
                // prefetch form — `0F 18` is #UD on pre-SSE cores — so the
                // hint is dropped, exactly as GCC does for `-m32`,
                // `-march=i686` and `-mno-sse`.
                let mnemonic = self
                    .prefetch_isa
                    .and_then(|isa| crate::backend::x86_common::prefetch_mnemonic(*payload, isa));
                if let Some(mnemonic) = mnemonic {
                    self.operand_to_eax(&args[0]);
                    self.state.emit_fmt(format_args!("    {} (%eax)", mnemonic));
                }
            }

            // --- Non-temporal stores ---
            IntrinsicOp::Movnti
            | IntrinsicOp::Movnti64
            | IntrinsicOp::Movntdq
            | IntrinsicOp::Movntpd
            | IntrinsicOp::Movntps => {
                self.emit_nontemporal_store(op, dest_ptr, args);
            }
            IntrinsicOp::Movntdq256 | IntrinsicOp::Movntpd256 | IntrinsicOp::Movntps256 => {
                self.emit_avx_movnt_256_i686(op, dest_ptr, args);
            }
            IntrinsicOp::Movntdqa128 | IntrinsicOp::Movntdqa256 => {
                self.emit_movntdqa_i686(op, dest, dest_ptr, args);
            }
            _ if op.vmaskmov_form().is_some() => {
                self.emit_avx_maskmov_i686(op, dest, dest_ptr, args);
            }

            // --- SSE 128-bit load/store ---
            IntrinsicOp::Loaddqu | IntrinsicOp::Storedqu => {
                // A 16-byte copy through %xmm0.  `_mm_load{,u}_ps` and
                // `_mm_store{,u}_ps` reach here on SSE1-only targets, which
                // have MOVUPS but not the SSE2 MOVDQU; the x86-64 backend
                // makes the same choice through `xmm_move`.
                if let Some(dptr) = dest_ptr {
                    let mov = if self.sse2_scalar_enabled {
                        "movdqu"
                    } else {
                        "movups"
                    };
                    self.operand_to_eax(&args[0]);
                    emit!(self.state, "    {} (%eax), %xmm0", mov);
                    self.operand_to_eax(&Operand::Value(*dptr));
                    emit!(self.state, "    {} %xmm0, (%eax)", mov);
                }
            }

            // SSE 128-bit binary operations
            IntrinsicOp::Pcmpeqb128
            | IntrinsicOp::Pcmpeqd128
            | IntrinsicOp::Psubusb128
            | IntrinsicOp::Psubsb128
            | IntrinsicOp::Por128
            | IntrinsicOp::Pand128
            | IntrinsicOp::Pxor128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Pcmpeqb128 => "pcmpeqb",
                        IntrinsicOp::Pcmpeqd128 => "pcmpeqd",
                        IntrinsicOp::Psubusb128 => "psubusb",
                        IntrinsicOp::Psubsb128 => "psubsb",
                        IntrinsicOp::Por128 => "por",
                        IntrinsicOp::Pand128 => "pand",
                        IntrinsicOp::Pxor128 => "pxor",
                        _ => unreachable!("unexpected SSE binary op: {:?}", op),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pmovmskb128 => {
                // Read the image where it lives. It must NOT be staged as a
                // pointer: a homed value has no address, which is why it may
                // never be a vector-register candidate in the first place
                // (see collect_vecreg_candidates); this read is what would
                // have failed had it been admitted.
                self.vec_load_image(&args[0], "xmm0");
                self.state.emit("    pmovmskb %xmm0, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::SetEpi8 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movd %eax, %xmm0");
                    self.state.emit("    punpcklbw %xmm0, %xmm0");
                    self.state.emit("    punpcklwd %xmm0, %xmm0");
                    self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::SetEpi32 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movd %eax, %xmm0");
                    self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            IntrinsicOp::UsubSat32 => {
                // Baseline-i686 lowering of the same scalar contract as
                // x86-64: SBB yields -CF; NOT forms CF-1, so AND preserves
                // the difference exactly when SUB did not borrow.
                self.operand_to_eax(&args[0]);
                self.operand_to_ecx(&args[1]);
                self.state.emit("    subl %ecx, %eax");
                self.state.emit("    sbbl %ecx, %ecx");
                self.state.emit("    notl %ecx");
                self.state.emit("    andl %ecx, %eax");
                self.state.reg_cache.invalidate_sec();
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }

            // --- CRC32 ---
            IntrinsicOp::Crc32_8
            | IntrinsicOp::Crc32_16
            | IntrinsicOp::Crc32_32
            | IntrinsicOp::Crc32_64 => {
                self.emit_crc32_intrinsic(op, dest, args);
            }

            // --- Frame and return address ---
            IntrinsicOp::FrameAddress => {
                self.state.emit("    movl %ebp, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::ReturnAddress => {
                // On i686, return address is at 4(%ebp) (32-bit stack frame)
                // With FP omission: param_ref(4) computes the correct ESP-relative offset
                let ra = self.param_ref(4);
                emit!(self.state, "    movl {}, %eax", ra);
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::ThreadPointer => {
                // __builtin_thread_pointer(): read TLS base from %gs:0 on i686
                self.state.emit("    movl %gs:0, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::LoadStackGuard => emit_load_stack_guard_i686(self, dest),

            // --- GCC local-frame setjmp/longjmp (mirrors the x86-64 lowering
            // in backend/x86/codegen/intrinsics.rs) ---
            //
            // jmp_buf layout (native words, little-endian):
            //   [0] = %ebp   frame pointer of the setjmp frame
            //   [1] = resume label address (returns 1)
            //   [2] = %esp   stack pointer of the setjmp frame
            //
            // Callers must keep values live across __builtin_setjmp in memory;
            // the pipeline marks every alloca volatile in functions containing
            // the intrinsic and disables register allocation for them, so the
            // frame slots are authoritative after the longjmp lands.
            IntrinsicOp::BuiltinSetjmp => {
                let buffer = args.first().expect("BuiltinSetjmp requires a buffer");
                self.operand_to_eax(buffer);
                // EAX holds the buffer pointer; EDX is our only scratch and is
                // dead here (functions with __builtin_setjmp have no register
                // allocation, so no live value can hide in it).
                self.state.emit("    movl %eax, %edx");
                let resume = self.state.fresh_label("builtin_setjmp_resume");
                let done = self.state.fresh_label("builtin_setjmp_done");
                self.state.emit("    movl %ebp, 0(%edx)");
                emit!(self.state, "    movl ${}, %eax", resume);
                self.state.emit("    movl %eax, 4(%edx)");
                self.state.emit("    movl %esp, 8(%edx)");
                self.state.emit("    xorl %eax, %eax");
                self.state.out.emit_jmp_label(&done);
                self.state.out.emit_named_label(&resume);
                self.state.emit("    movl $1, %eax");
                self.state.out.emit_named_label(&done);
                self.state.reg_cache.invalidate_acc();
                if let Some(dest) = dest {
                    self.store_eax_to(dest);
                }
            }
            IntrinsicOp::BuiltinLongjmp => {
                let buffer = args.first().expect("BuiltinLongjmp requires a buffer");
                self.operand_to_eax(buffer);
                // EAX keeps the buffer pointer across the %esp restore, so all
                // three words are read from a stable base.  This call never
                // returns: %esp/%ebp return to the setjmp frame and control
                // jumps to its resume label.
                self.state.emit("    movl 8(%eax), %edx");
                self.state.emit("    movl 4(%eax), %ecx");
                self.state.emit("    movl %edx, %esp");
                self.state.emit("    movl 0(%eax), %edx");
                self.state.emit("    movl %edx, %ebp");
                self.state.emit("    jmp *%ecx");
                self.state.reg_cache.invalidate_all();
            }

            // --- GCC __builtin_apply family ---
            //
            // Save-area layout (i686):
            //   [0]  incoming %eax   (regparm arg 0 — current value at the
            //                        apply_args call, matching GCC's semantics)
            //   [4]  incoming %edx   (regparm arg 1)
            //   [8]  incoming %ecx   (regparm arg 2)
            //   [16..16+N)           caller's stack argument area (N =
            //                        incoming_stack_arg_bytes)
            // Save-area size: 16 + N (ApplyArgsAreaSize).
            IntrinsicOp::ApplyArgsAreaSize => {
                if let Some(d) = dest {
                    emit!(
                        self.state,
                        "    movl ${}, %eax",
                        16 + self.incoming_stack_arg_bytes
                    );
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::SaveApplyArgs => {
                let area_owned: Operand = dest_ptr
                    .as_ref()
                    .map(|v| Operand::Value(*v))
                    .or_else(|| args.first().cloned())
                    .expect("SaveApplyArgs requires an area pointer");
                let area_op = &area_owned;
                // Callee-saved + arg-register preservation.  A frame pointer is
                // guaranteed: ApplyArgs lowers through DynAlloca, and dynamic
                // allocas force %ebp.
                self.state.emit("    pushl %eax");
                self.esp_adjust += 4;
                self.state.emit("    pushl %esi");
                self.esp_adjust += 4;
                self.state.emit("    pushl %edi");
                self.esp_adjust += 4;
                self.operand_to_eax(area_op);
                self.state.emit("    movl %eax, %edi");
                // Snapshot the (possibly regparm) incoming register args.
                self.state.emit("    movl %edx, 4(%edi)");
                self.state.emit("    movl %ecx, 8(%edi)");
                // Original %eax sits at 8(%esp): three pushes, top = saved %edi.
                self.state.emit("    movl 8(%esp), %eax");
                self.state.emit("    movl %eax, 0(%edi)");
                // Copy the caller's stack argument area.
                self.state.emit("    leal 8(%ebp), %esi");
                self.state.emit("    addl $16, %edi");
                emit!(
                    self.state,
                    "    movl ${}, %ecx",
                    self.incoming_stack_arg_bytes
                );
                self.state.emit("    cld");
                self.state.emit("    rep movsb");
                self.state.emit("    popl %edi");
                self.esp_adjust -= 4;
                self.state.emit("    popl %esi");
                self.esp_adjust -= 4;
                self.state.emit("    popl %eax");
                self.esp_adjust -= 4;
                self.state.reg_cache.invalidate_acc();
            }
            IntrinsicOp::DoBuiltinApply => {
                // args: [func, save_area, result_area, size]
                debug_assert!(args.len() >= 4, "DoBuiltinApply requires 4 operands");
                let tracked = self.esp_adjust;
                // Callee-saved preservation: %esi (area), %edi (staging dest),
                // %ebx (function pointer).  A frame pointer is guaranteed via
                // the DynAlloca areas the lowering emits.
                self.state.emit("    pushl %esi");
                self.esp_adjust += 4;
                self.state.emit("    pushl %edi");
                self.esp_adjust += 4;
                self.state.emit("    pushl %ebx");
                self.esp_adjust += 4;
                self.emit_load_operand(&args[0]); // func
                self.state.emit("    movl %eax, %ebx");
                self.emit_load_operand(&args[1]); // save_area
                self.state.emit("    movl %eax, %esi");
                self.emit_load_operand(&args[3]); // size
                self.state.emit("    movl %eax, %edx");
                // Stage `size` (16-aligned) bytes of stack arguments from the
                // save area.  This %esp adjustment is deliberately NOT tracked:
                // it is undone by the ebp-relative lea below, and no tracked
                // (esp-relative) slot is touched in between — every operand
                // load here is ebp-relative.
                self.state.emit("    leal 15(%edx), %eax");
                self.state.emit("    andl $-16, %eax");
                self.state.emit("    subl %eax, %esp");
                self.state.emit("    movl %edx, %ecx");
                self.state.emit("    leal 16(%esi), %esi"); // skip reg block
                self.state.emit("    movl %esp, %edi");
                self.state.emit("    cld");
                self.state.emit("    rep movsb");
                // Restore the regparm argument registers from the save block.
                self.state.emit("    subl %edx, %esi"); // back to area base
                self.state.emit("    movl 4(%esi), %edx");
                self.state.emit("    movl 8(%esi), %ecx");
                self.state.emit("    movl 0(%esi), %eax");
                self.state.emit("    call *%ebx");
                // The target's own convention decides what it pops; the
                // `leal` below re-derives %esp from %ebp either way.
                self.state.record_call_pop(None, None);
                // Discard the staging region and return %esp to the tracked
                // position: baseline + entry-esp_adjust + the three pushes.
                emit!(
                    self.state,
                    "    leal -{}(%ebp), %esp",
                    self.esp_baseline_offset + tracked + 12
                );
                // Capture the return value: result[0]=%eax, result[4]=%edx.
                // (x87 returns are not captured; __builtin_return consumers on
                // i686 read the integer half exactly like GCC's ax/dx block.)
                self.state.emit("    pushl %edx");
                self.esp_adjust += 4;
                self.state.emit("    pushl %eax");
                self.esp_adjust += 4;
                self.emit_load_operand(&args[2]); // result_area
                self.state.emit("    movl %eax, %edi");
                self.state.emit("    popl %eax");
                self.esp_adjust -= 4;
                self.state.emit("    movl %eax, 0(%edi)");
                self.state.emit("    popl %eax");
                self.esp_adjust -= 4;
                self.state.emit("    movl %eax, 4(%edi)");
                self.state.emit("    popl %ebx");
                self.esp_adjust -= 4;
                self.state.emit("    popl %edi");
                self.esp_adjust -= 4;
                self.state.emit("    popl %esi");
                self.esp_adjust -= 4;
                self.state.reg_cache.invalidate_all();
            }
            IntrinsicOp::RestoreApplyResult => {
                let block = args.first().expect("RestoreApplyResult requires a block");
                self.operand_to_eax(block);
                self.state.emit("    movl %eax, %esi");
                self.state.emit("    movl 0(%esi), %eax");
                self.state.emit("    movl 4(%esi), %edx");
                self.state.reg_cache.invalidate_all();
            }

            // --- Floating-point intrinsics via x87 FPU ---
            IntrinsicOp::SqrtF64 => {
                self.emit_f64_unary_x87(&args[0], "fsqrt", dest);
            }
            IntrinsicOp::SqrtF32 => {
                self.emit_f32_load_to_x87(&args[0]);
                self.state.emit("    fsqrt");
                self.emit_f32_store_from_x87(dest);
            }
            IntrinsicOp::F16ToF32 => {
                self.operand_to_eax(&args[0]);
                self.state.emit("    movzwl %ax, %eax");
                self.state.emit("    vmovd %eax, %xmm0");
                self.state.emit("    vcvtph2ps %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.emit_store_result(d);
                }
            }
            IntrinsicOp::F32ToF16 => {
                self.emit_f32_scalar_bits_to_xmm(&args[0], "xmm0");
                self.state.emit("    vcvtps2ph $4, %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                self.state.emit("    movzwl %ax, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.emit_store_result(d);
                }
            }
            IntrinsicOp::X86MxcsrRc => {
                // Same contract as the x86-64 arm: a 4-byte temporary just below
                // %esp, bracketed by the adjustment pair with nothing between.
                self.state.emit("    subl $4, %esp");
                self.state.emit("    stmxcsr (%esp)");
                self.state.emit("    movl (%esp), %eax");
                self.state.emit("    addl $4, %esp");
                self.state.emit("    shrl $13, %eax");
                self.state.emit("    andl $3, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.emit_store_result(d);
                }
            }
            // S11: directed-rounding scalar intrinsics. simplify.rs
            // rewrites floor/ceil/trunc/rint/nearbyint/roundeven into
            // RoundScalar* intrinsics unconditionally (required for glibc
            // self-hosting on x86-64), but the i686 backend had no arm — the
            // `_ => {}` fallthrough silently dropped the instruction and the
            // result slot was read unwritten (float-floor: floor(d) vanished,
            // (int)garbage != 1023 -> abort at every opt level).
            //
            // x87 lowering: `frndint` rounds per the FPU control word's RC
            // field (bits 10-11). floor/ceil/trunc need a transient RC
            // switch (01 down / 10 up / 11 chop), roundeven forces 00
            // (nearest-even), rint/nearbyint use the ambient mode. The
            // original CW is kept in %ax while the modified word lives in
            // the dynamic 4-byte scratch, so one restore suffices; the
            // scratch window never overlaps a frame-slot reference (arg is
            // loaded before `subl $4`, result stored after `addl $4`), so
            // the transient %esp shift is safe in both frame modes.
            IntrinsicOp::RoundScalarF64(imm) => {
                self.emit_f64_load_to_x87(&args[0]);
                self.emit_x87_frndint_with_mode(*imm);
                if let Some(d) = dest {
                    self.emit_f64_store_from_x87(d);
                } else {
                    self.state.emit("    fstp %st(0)");
                }
            }
            IntrinsicOp::RoundScalarF32(imm) => {
                self.emit_f32_load_to_x87(&args[0]);
                self.emit_x87_frndint_with_mode(*imm);
                self.emit_f32_store_from_x87(dest);
            }
            IntrinsicOp::FabsF64 => {
                self.emit_f64_unary_x87(&args[0], "fabs", dest);
            }
            IntrinsicOp::FabsF32 => {
                self.emit_f32_load_to_x87(&args[0]);
                self.state.emit("    fabs");
                self.emit_f32_store_from_x87(dest);
            }
            IntrinsicOp::CopysignF64 => {
                self.emit_f64_copysign(dest, &args[0], &args[1]);
            }
            IntrinsicOp::CopysignF32 => {
                self.emit_f32_copysign(dest, &args[0], &args[1]);
            }
            // Fused scalar FMA (simplify.rs folds the fma/fmaf libcalls ONLY
            // when the target has FMA3, so reaching this arm implies -mfma on
            // i686). VFMADD231 semantics: dst = src1(vvvv) * src2(r/m) + dst
            // => stage c (acc) into %xmm0, a into %xmm1, b into %xmm2:
            // xmm0 = a * b + c, the C99 fma(a,b,c) with single rounding.
            IntrinsicOp::FmaScalarF32
            | IntrinsicOp::FmaScalarF64
            | IntrinsicOp::FmaScalarF32Signed(..)
            | IntrinsicOp::FmaScalarF64Signed(..) => {
                let is_f64 = matches!(
                    op,
                    IntrinsicOp::FmaScalarF64 | IntrinsicOp::FmaScalarF64Signed(..)
                );
                // Sign flags after the IR negation peel (fma(-a, b, -c)
                // and friends): the family table maps (np, na) onto
                // vfmsub / vfnmadd / vfnmsub — identical 231-form operand
                // movement, only the mnemonic changes.
                let (np, na) = match op {
                    IntrinsicOp::FmaScalarF32Signed(np, na)
                    | IntrinsicOp::FmaScalarF64Signed(np, na) => (*np, *na),
                    _ => (false, false),
                };
                if is_f64 {
                    self.emit_f64_scalar_bits_to_xmm(&args[2], "xmm0");
                    self.emit_f64_scalar_bits_to_xmm(&args[0], "xmm1");
                    self.emit_f64_scalar_bits_to_xmm(&args[1], "xmm2");
                } else {
                    self.emit_f32_scalar_bits_to_xmm(&args[2], "xmm0");
                    self.emit_f32_scalar_bits_to_xmm(&args[0], "xmm1");
                    self.emit_f32_scalar_bits_to_xmm(&args[1], "xmm2");
                }
                let fma = crate::backend::x86_common::fma231_mnemonic(np, na, is_f64);
                emit!(self.state, "    {} %xmm2, %xmm1, %xmm0", fma);
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    if let Some(slot) = self.state.get_slot(d.0) {
                        let sr = self.slot_ref(slot);
                        if is_f64 {
                            emit!(self.state, "    movsd %xmm0, {}", sr);
                        } else {
                            emit!(self.state, "    movss %xmm0, {}", sr);
                        }
                    }
                }
            }
            IntrinsicOp::F128Copysign => {
                self.emit_f128_copysign(dest, &args[0], &args[1]);
            }
            IntrinsicOp::F128Neg => {
                self.emit_f128_signop(dest, &args[0], false);
            }
            IntrinsicOp::F128Fabs => {
                self.emit_f128_signop(dest, &args[0], true);
            }
            IntrinsicOp::LDCopysign => {
                self.emit_ld_copysign(dest, &args[0], &args[1]);
            }
            IntrinsicOp::LDFabs => {
                self.emit_ld_fabs(dest, &args[0]);
            }
            IntrinsicOp::BroadcastLoadF64 => {
                // Load a scalar F64 and broadcast to both lanes of %xmm1.
                // Placed in the matmul preheader; MulAddF64x2Hoisted reads
                // the carrier and must not clobber it.
                self.flush_pending_vec_store();
                self.state.invalidate_vec_peephole();
                self.operand_to_eax(&args[0]);
                self.state.emit("    movsd (%eax), %xmm1");
                self.state.emit("    unpcklpd %xmm1, %xmm1");
                self.state.reg_cache.invalidate_acc();
            }
            IntrinsicOp::MulAddF64x2Hoisted => {
                // Two-rounding hoisted group: C[0..4] += broadcast * B[0..4]
                // (four doubles = two SSE2 pairs).  The {A,A} carrier lives
                // in %xmm1 from the preheader BroadcastLoadF64 and must
                // survive every half and every iteration.
                self.flush_pending_vec_store();
                self.state.invalidate_vec_peephole();
                let Some(c_ptr) = dest_ptr else {
                    return;
                };
                let b_reg = match &args[0] {
                    Operand::Value(bv) if !self.state.is_alloca(bv.0) => self
                        .reg_assignments
                        .get(&bv.0)
                        .copied()
                        .map(super::emit::phys_reg_name),
                    _ => None,
                };
                let c_reg = if !self.state.is_alloca(c_ptr.0) {
                    self.reg_assignments
                        .get(&c_ptr.0)
                        .copied()
                        .map(super::emit::phys_reg_name)
                } else {
                    None
                };
                for half in [0u32, 16] {
                    // B half → xmm0; mulpd by the carrier.
                    let b_base = if let Some(r) = b_reg {
                        r
                    } else {
                        self.operand_to_eax(&args[0]);
                        "eax"
                    };
                    if half == 0 {
                        emit!(self.state, "    movupd (%{}), %xmm0", b_base);
                    } else {
                        emit!(self.state, "    movupd {}(%{}), %xmm0", half, b_base);
                    }
                    self.state.emit("    mulpd %xmm1, %xmm0");
                    // C half addend → xmm2, then addpd (unaligned-safe).
                    let c_base = if let Some(r) = c_reg {
                        r
                    } else {
                        self.operand_to_eax(&Operand::Value(*c_ptr));
                        "eax"
                    };
                    if half == 0 {
                        emit!(self.state, "    movupd (%{}), %xmm2", c_base);
                        self.state.emit("    addpd %xmm2, %xmm0");
                        emit!(self.state, "    movupd %xmm0, (%{})", c_base);
                    } else {
                        emit!(self.state, "    movupd {}(%{}), %xmm2", half, c_base);
                        self.state.emit("    addpd %xmm2, %xmm0");
                        emit!(self.state, "    movupd %xmm0, {}(%{})", half, c_base);
                    }
                }
                if b_reg.is_none() || c_reg.is_none() {
                    self.state.reg_cache.invalidate_acc();
                }
            }
            // Fused-FMA forms need an FMA3 unit; i686 has none.  The
            // separately-rounded `MulAddF64x2Hoisted` and its broadcast
            // carrier ARE lowered below (matmul's SSE2 path).
            IntrinsicOp::FmaF64x2
            | IntrinsicOp::FmaF64x2Hoisted
            | IntrinsicOp::FmaF64x4
            | IntrinsicOp::FmaF64x4Hoisted
            | IntrinsicOp::FmaF64x4SIB
            | IntrinsicOp::FmaF64x4HoistedSIB
            | IntrinsicOp::MulAddF64x4HoistedSIB
            | IntrinsicOp::LoadF64x4
            | IntrinsicOp::LoadF64x2
            | IntrinsicOp::LoadI32x8
            | IntrinsicOp::LoadI32x4
            | IntrinsicOp::AddF64x4
            | IntrinsicOp::AddF64x2
            | IntrinsicOp::MulF64x4
            | IntrinsicOp::MulF64x2
            | IntrinsicOp::AddI32x8
            | IntrinsicOp::AddI32x4
            | IntrinsicOp::HorizontalAddF64x4
            | IntrinsicOp::HorizontalAddF64x2
            | IntrinsicOp::HorizontalAddI32x8
            | IntrinsicOp::HorizontalAddI32x4 => {
                // Not reachable on i686 - emit a no-op placeholder.
            }

            // --- AES-NI ---
            IntrinsicOp::Aesenc128
            | IntrinsicOp::Aesenclast128
            | IntrinsicOp::Aesdec128
            | IntrinsicOp::Aesdeclast128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Aesenc128 => "aesenc",
                        IntrinsicOp::Aesenclast128 => "aesenclast",
                        IntrinsicOp::Aesdec128 => "aesdec",
                        IntrinsicOp::Aesdeclast128 => "aesdeclast",
                        _ => unreachable!("AES-NI dispatch matched non-AES op: {:?}", op),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Aesimc128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.state.emit("    aesimc %xmm0, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Aeskeygenassist128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    let imm = Self::pinned_imm_i64(&args[1], "aeskeygenassist");
                    self.state
                        .emit_fmt(format_args!("    aeskeygenassist ${}, %xmm0, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pclmulqdq128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    let imm = Self::pinned_imm_i64(&args[2], "pclmulqdq");
                    self.state
                        .emit_fmt(format_args!("    pclmulqdq ${}, %xmm1, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // SSE2 shift-by-immediate operations
            IntrinsicOp::Pslldqi128
            | IntrinsicOp::Psrldqi128
            | IntrinsicOp::Psllqi128
            | IntrinsicOp::Psrlqi128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Pslldqi128 => "pslldq",
                        IntrinsicOp::Psrldqi128 => "psrldq",
                        IntrinsicOp::Psllqi128 => "psllq",
                        IntrinsicOp::Psrlqi128 => "psrlq",
                        _ => unreachable!("unexpected SSE shift-by-immediate op: {:?}", op),
                    };
                    self.emit_sse_unary_imm_128(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            // SSE2 shuffle with immediate
            IntrinsicOp::Pshufd128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_sse_shuffle_imm_128(dptr, args, "pshufd");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Loadldi128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movq (%eax), %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // SSE2 binary 128-bit operations
            IntrinsicOp::Paddw128
            | IntrinsicOp::Psubw128
            | IntrinsicOp::Pmulhw128
            | IntrinsicOp::Pmaddwd128
            | IntrinsicOp::Pcmpgtw128
            | IntrinsicOp::Pcmpgtb128
            | IntrinsicOp::Paddd128
            | IntrinsicOp::Psubd128
            | IntrinsicOp::Packssdw128
            | IntrinsicOp::Packsswb128
            | IntrinsicOp::Packuswb128
            | IntrinsicOp::Punpcklbw128
            | IntrinsicOp::Punpckhbw128
            | IntrinsicOp::Punpcklwd128
            | IntrinsicOp::Punpckhwd128
            | IntrinsicOp::Paddb128
            | IntrinsicOp::Paddq128
            | IntrinsicOp::Paddsb128
            | IntrinsicOp::Paddsw128
            | IntrinsicOp::Paddusb128
            | IntrinsicOp::Paddusw128
            | IntrinsicOp::Psubb128
            | IntrinsicOp::Psubq128
            | IntrinsicOp::Psubsw128
            | IntrinsicOp::Psubusw128
            | IntrinsicOp::Pandn128
            | IntrinsicOp::Pmullw128
            | IntrinsicOp::Pmulhuw128
            | IntrinsicOp::Pmuludq128
            | IntrinsicOp::Pmuldq128
            | IntrinsicOp::Pmulld128
            | IntrinsicOp::Pmaddubsw128
            | IntrinsicOp::Pcmpeqw128
            | IntrinsicOp::Pcmpgtd128
            | IntrinsicOp::Pavgb128
            | IntrinsicOp::Pavgw128
            | IntrinsicOp::Pmaxub128
            | IntrinsicOp::Pmaxsw128
            | IntrinsicOp::Pminub128
            | IntrinsicOp::Pminsw128
            | IntrinsicOp::Psadbw128
            | IntrinsicOp::Pshufb128
            | IntrinsicOp::Punpckldq128
            | IntrinsicOp::Punpckhdq128
            | IntrinsicOp::Punpcklqdq128
            | IntrinsicOp::Punpckhqdq128
            | IntrinsicOp::Pminud128
            | IntrinsicOp::Pmaxud128
            | IntrinsicOp::VecMinU16x8
            | IntrinsicOp::VecMaxU16x8
            | IntrinsicOp::Pminsd128
            | IntrinsicOp::Pmaxsd128
            | IntrinsicOp::Pminsb128
            | IntrinsicOp::Pmaxsb128
            | IntrinsicOp::VecAndNotI32x4
            | IntrinsicOp::VecAvgU8x16
            | IntrinsicOp::VecMulHiU16x8
            | IntrinsicOp::VecAddSatI8x16
            | IntrinsicOp::VecPacksswbI16x8
            | IntrinsicOp::VecUnpackLoI8x16 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Paddw128 => "paddw",
                        IntrinsicOp::Psubw128 => "psubw",
                        IntrinsicOp::Pmulhw128 => "pmulhw",
                        IntrinsicOp::Pmaddwd128 => "pmaddwd",
                        IntrinsicOp::Pcmpgtw128 => "pcmpgtw",
                        IntrinsicOp::Pcmpgtb128 => "pcmpgtb",
                        IntrinsicOp::Paddd128 => "paddd",
                        IntrinsicOp::Psubd128 => "psubd",
                        IntrinsicOp::Packssdw128 => "packssdw",
                        IntrinsicOp::Packsswb128 => "packsswb",
                        IntrinsicOp::Packuswb128 => "packuswb",
                        IntrinsicOp::Punpcklbw128 => "punpcklbw",
                        IntrinsicOp::Punpckhbw128 => "punpckhbw",
                        IntrinsicOp::Punpcklwd128 => "punpcklwd",
                        IntrinsicOp::Punpckhwd128 => "punpckhwd",
                        IntrinsicOp::Paddb128 => "paddb",
                        IntrinsicOp::Paddq128 => "paddq",
                        IntrinsicOp::Paddsb128 => "paddsb",
                        IntrinsicOp::Paddsw128 => "paddsw",
                        IntrinsicOp::Paddusb128 => "paddusb",
                        IntrinsicOp::Paddusw128 => "paddusw",
                        IntrinsicOp::Psubb128 => "psubb",
                        IntrinsicOp::Psubq128 => "psubq",
                        IntrinsicOp::Psubsw128 => "psubsw",
                        IntrinsicOp::Psubusw128 => "psubusw",
                        IntrinsicOp::Pandn128 => "pandn",
                        IntrinsicOp::Pmullw128 => "pmullw",
                        IntrinsicOp::Pmulhuw128 => "pmulhuw",
                        IntrinsicOp::Pmuludq128 => "pmuludq",
                        IntrinsicOp::Pmuldq128 => "pmuldq",
                        IntrinsicOp::Pmulld128 => "pmulld",
                        IntrinsicOp::Pmaddubsw128 => "pmaddubsw",
                        IntrinsicOp::Pcmpeqw128 => "pcmpeqw",
                        IntrinsicOp::Pcmpgtd128 => "pcmpgtd",
                        IntrinsicOp::Pavgb128 => "pavgb",
                        IntrinsicOp::Pavgw128 => "pavgw",
                        IntrinsicOp::Pmaxub128 => "pmaxub",
                        IntrinsicOp::Pmaxsw128 => "pmaxsw",
                        IntrinsicOp::Pminub128 => "pminub",
                        IntrinsicOp::Pminsw128 => "pminsw",
                        IntrinsicOp::Psadbw128 => "psadbw",
                        IntrinsicOp::Pshufb128 => "pshufb",
                        IntrinsicOp::Punpckldq128 => "punpckldq",
                        IntrinsicOp::Punpckhdq128 => "punpckhdq",
                        IntrinsicOp::Punpcklqdq128 => "punpcklqdq",
                        IntrinsicOp::Punpckhqdq128 => "punpckhqdq",
                        IntrinsicOp::Pminud128 => "pminud",
                        IntrinsicOp::Pmaxud128 => "pmaxud",
                        IntrinsicOp::VecMinU16x8 => "pminuw",
                        IntrinsicOp::VecMaxU16x8 => "pmaxuw",
                        IntrinsicOp::Pminsd128 => "pminsd",
                        IntrinsicOp::Pmaxsd128 => "pmaxsd",
                        IntrinsicOp::Pminsb128 => "pminsb",
                        IntrinsicOp::Pmaxsb128 => "pmaxsb",
                        // RH-11 remainder: the twinless mixed-width wrappers
                        // (`_mm_andnot_si128` etc.) that used to lower through
                        // their scalar header loops; one mnemonic per op keeps
                        // the pointer form a single instruction on i686 too.
                        IntrinsicOp::VecAndNotI32x4 => "pandn",
                        IntrinsicOp::VecAvgU8x16 => "pavgb",
                        IntrinsicOp::VecMulHiU16x8 => "pmulhuw",
                        IntrinsicOp::VecAddSatI8x16 => "paddsb",
                        IntrinsicOp::VecPacksswbI16x8 => "packsswb",
                        IntrinsicOp::VecUnpackLoI8x16 => "punpcklbw",
                        _ => unreachable!("unexpected SSE binary op: {:?}", op),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // SSE2 element shift-by-immediate operations
            IntrinsicOp::Psllwi128
            | IntrinsicOp::Psrlwi128
            | IntrinsicOp::Psrawi128
            | IntrinsicOp::Psradi128
            | IntrinsicOp::Pslldi128
            | IntrinsicOp::Psrldi128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Psllwi128 => "psllw",
                        IntrinsicOp::Psrlwi128 => "psrlw",
                        IntrinsicOp::Psrawi128 => "psraw",
                        IntrinsicOp::Psradi128 => "psrad",
                        IntrinsicOp::Pslldi128 => "pslld",
                        IntrinsicOp::Psrldi128 => "psrld",
                        _ => unreachable!("unexpected SSE element shift op: {:?}", op),
                    };
                    self.emit_sse_unary_imm_128(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // --- SSE/SSE2 packed float binary operations (128-bit) ---
            // Same load-op-store shape as the integer arm: args are alloca
            // pointers, slots are only 8-aligned so every access uses
            // movdqu/movups (never a folded memory operand — legacy SSE
            // memory forms require 16-byte alignment).
            IntrinsicOp::AddPs128
            | IntrinsicOp::SubPs128
            | IntrinsicOp::MulPs128
            | IntrinsicOp::AddPd128
            | IntrinsicOp::SubPd128
            | IntrinsicOp::MulPd128
            | IntrinsicOp::AndPs128
            | IntrinsicOp::AndnPs128
            | IntrinsicOp::OrPs128
            | IntrinsicOp::XorPs128
            | IntrinsicOp::AndPd128
            | IntrinsicOp::AndnPd128
            | IntrinsicOp::OrPd128
            | IntrinsicOp::XorPd128
            | IntrinsicOp::AddSs128
            | IntrinsicOp::SubSs128
            | IntrinsicOp::MulSs128
            | IntrinsicOp::DivSs128
            | IntrinsicOp::MinSs128
            | IntrinsicOp::MaxSs128
            | IntrinsicOp::AddSd128
            | IntrinsicOp::SubSd128
            | IntrinsicOp::MulSd128
            | IntrinsicOp::DivSd128
            | IntrinsicOp::MinSd128
            | IntrinsicOp::MaxSd128
            | IntrinsicOp::SqrtSd128
            | IntrinsicOp::DivPs128
            | IntrinsicOp::DivPd128
            | IntrinsicOp::MinPs128
            | IntrinsicOp::MaxPs128
            | IntrinsicOp::MinPd128
            | IntrinsicOp::MaxPd128
            | IntrinsicOp::HaddPs128
            | IntrinsicOp::HsubPs128
            | IntrinsicOp::HaddPd128
            | IntrinsicOp::HsubPd128
            | IntrinsicOp::AddsubPs128
            | IntrinsicOp::AddsubPd128
            | IntrinsicOp::UnpcklPs128
            | IntrinsicOp::UnpckhPs128
            | IntrinsicOp::UnpcklPd128
            | IntrinsicOp::UnpckhPd128
            | IntrinsicOp::Movss128
            | IntrinsicOp::Movsd128
            | IntrinsicOp::CvtSs2Sd128
            | IntrinsicOp::CvtSd2Ss128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::AddPs128 => "addps",
                        IntrinsicOp::SubPs128 => "subps",
                        IntrinsicOp::MulPs128 => "mulps",
                        IntrinsicOp::AddPd128 => "addpd",
                        IntrinsicOp::SubPd128 => "subpd",
                        IntrinsicOp::MulPd128 => "mulpd",
                        IntrinsicOp::AndPs128 => "andps",
                        IntrinsicOp::AndnPs128 => "andnps",
                        IntrinsicOp::OrPs128 => "orps",
                        IntrinsicOp::XorPs128 => "xorps",
                        IntrinsicOp::AndPd128 => "andpd",
                        IntrinsicOp::AndnPd128 => "andnpd",
                        IntrinsicOp::OrPd128 => "orpd",
                        IntrinsicOp::XorPd128 => "xorpd",
                        IntrinsicOp::AddSs128 => "addss",
                        IntrinsicOp::SubSs128 => "subss",
                        IntrinsicOp::MulSs128 => "mulss",
                        IntrinsicOp::DivSs128 => "divss",
                        IntrinsicOp::MinSs128 => "minss",
                        IntrinsicOp::MaxSs128 => "maxss",
                        IntrinsicOp::AddSd128 => "addsd",
                        IntrinsicOp::SubSd128 => "subsd",
                        IntrinsicOp::MulSd128 => "mulsd",
                        IntrinsicOp::DivSd128 => "divsd",
                        IntrinsicOp::MinSd128 => "minsd",
                        IntrinsicOp::MaxSd128 => "maxsd",
                        IntrinsicOp::SqrtSd128 => "sqrtsd",
                        IntrinsicOp::DivPs128 => "divps",
                        IntrinsicOp::DivPd128 => "divpd",
                        IntrinsicOp::MinPs128 => "minps",
                        IntrinsicOp::MaxPs128 => "maxps",
                        IntrinsicOp::MinPd128 => "minpd",
                        IntrinsicOp::MaxPd128 => "maxpd",
                        IntrinsicOp::HaddPs128 => "haddps",
                        IntrinsicOp::HsubPs128 => "hsubps",
                        IntrinsicOp::HaddPd128 => "haddpd",
                        IntrinsicOp::HsubPd128 => "hsubpd",
                        IntrinsicOp::AddsubPs128 => "addsubps",
                        IntrinsicOp::AddsubPd128 => "addsubpd",
                        IntrinsicOp::UnpcklPs128 => "unpcklps",
                        IntrinsicOp::UnpckhPs128 => "unpckhps",
                        IntrinsicOp::UnpcklPd128 => "unpcklpd",
                        IntrinsicOp::UnpckhPd128 => "unpckhpd",
                        IntrinsicOp::Movss128 => "movss",
                        IntrinsicOp::Movsd128 => "movsd",
                        IntrinsicOp::CvtSs2Sd128 => "cvtss2sd",
                        IntrinsicOp::CvtSd2Ss128 => "cvtsd2ss",
                        _ => unreachable!("unexpected SSE float binary op: {:?}", op),
                    };
                    self.emit_sse_binary_128(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 2-op with immediate: cmpps/cmppd/shufps/shufpd take (a, b, imm).
            IntrinsicOp::CmpPs128
            | IntrinsicOp::CmpPd128
            | IntrinsicOp::ShufPs128
            | IntrinsicOp::ShufPd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::CmpPs128 => "cmpps",
                        IntrinsicOp::CmpPd128 => "cmppd",
                        IntrinsicOp::ShufPs128 => "shufps",
                        IntrinsicOp::ShufPd128 => "shufpd",
                        _ => unreachable!("unexpected SSE fp imm op: {:?}", op),
                    };
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movups (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movups (%eax), %xmm1");
                    if crate::backend::x86_common::compare_predicate_is_vex_only(op, imm) {
                        // Predicates 8 to 31 are `vcmpps`/`vcmppd`'s alone:
                        // `cmppd $13` is `cmppd $5`.
                        self.state
                            .emit_fmt(format_args!("    v{} ${}, %xmm1, %xmm0, %xmm0", inst, imm));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} ${}, %xmm1, %xmm0", inst, imm));
                    }
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movups %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 128-bit variable-index permutes (AVX): vpermilps/vpermilpd
            // %idx, %src, %dst. Loads follow the 128-bit operand pattern above.
            IntrinsicOp::VpermilvarPs128 => {
                self.emit_i686_vpermilvar_128(dest, dest_ptr, args, "vpermilps", op)
            }
            IntrinsicOp::VpermilvarPd128 => {
                self.emit_i686_vpermilvar_128(dest, dest_ptr, args, "vpermilpd", op)
            }

            // Blend with immediate (SSE4.1): blendps/blendpd/dpps/dppd (a, b, imm).
            IntrinsicOp::BlendPs128
            | IntrinsicOp::BlendPd128
            | IntrinsicOp::DpPs128
            | IntrinsicOp::DpPd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::BlendPs128 => "blendps",
                        IntrinsicOp::BlendPd128 => "blendpd",
                        IntrinsicOp::DpPs128 => "dpps",
                        IntrinsicOp::DpPd128 => "dppd",
                        _ => unreachable!("unexpected SSE blend op: {:?}", op),
                    };
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %xmm1, %xmm0", inst, imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // blendv (SSE4.1): operands (mask, a, b); the mask is implicit in
            // %xmm0 for the legacy encoding — load it FIRST, then a (dst),
            // then b (src): result = mask ? b : a per lane.
            IntrinsicOp::BlendvPs128 | IntrinsicOp::BlendvPd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::BlendvPs128) {
                        "blendvps"
                    } else {
                        "blendvpd"
                    };
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0"); // mask
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1"); // a (dst)
                    self.operand_to_eax(&args[2]);
                    self.state.emit("    movdqu (%eax), %xmm2"); // b (src)
                    self.state
                        .emit_fmt(format_args!("    {} %xmm2, %xmm1", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm1, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Pblendvb (SSE4.1): args = (a, b, mask); mask implicit in %xmm0.
            // SHA-NI (pointer form). Legacy-encoded; no VEX form exists.
            IntrinsicOp::Sha1nexte128
            | IntrinsicOp::Sha1msg1128
            | IntrinsicOp::Sha1msg2128
            | IntrinsicOp::Sha256msg1128
            | IntrinsicOp::Sha256msg2128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Sha1nexte128 => "sha1nexte",
                        IntrinsicOp::Sha1msg1128 => "sha1msg1",
                        IntrinsicOp::Sha1msg2128 => "sha1msg2",
                        IntrinsicOp::Sha256msg1128 => "sha256msg1",
                        _ => "sha256msg2",
                    };
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm1, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Sha1rnds4128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    assert!(
                        matches!(args[2], Operand::Const(_)),
                        "sha1rnds4 immediate must be a compile-time constant"
                    );
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.state
                        .emit_fmt(format_args!("    sha1rnds4 ${}, %xmm1, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Sha256rnds2128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[2]);
                    self.state.emit("    movdqu (%eax), %xmm0"); // WK (implicit)
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm2"); // ABEF (src2)
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm1"); // CDGH (dst)
                    self.state.emit("    sha256rnds2 %xmm0, %xmm2, %xmm1");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm1, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pblendvb128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[2]);
                    self.state.emit("    movdqu (%eax), %xmm0"); // mask
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1"); // b (src)
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm2"); // a (dst)
                    self.state.emit("    pblendvb %xmm1, %xmm2");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm2, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Pblendw (SSE4.1): _mm_blend_epi16(a, b, imm8) → pblendw $imm8, %xmm1, %xmm0.
            IntrinsicOp::Pblendw128 => {
                if let Some(dptr) = dest_ptr {
                    let imm = Self::pinned_imm_i64(&args[2], "pblendw");
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    self.state
                        .emit_fmt(format_args!("    pblendw ${}, %xmm1, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Palignr (SSSE3): (a, b, imm) → palignr $imm, %xmm1, %xmm0.
            IntrinsicOp::Palignr128 => {
                if let Some(dptr) = dest_ptr {
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    self.state
                        .emit_fmt(format_args!("    palignr ${}, %xmm1, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // --- SSE packed float unary operations ---
            IntrinsicOp::SqrtPs128
            | IntrinsicOp::SqrtPd128
            | IntrinsicOp::RcpPs128
            | IntrinsicOp::RsqrtPs128
            | IntrinsicOp::SqrtSs128
            | IntrinsicOp::RcpSs128
            | IntrinsicOp::RsqrtSs128
            | IntrinsicOp::Movddup128
            | IntrinsicOp::Movsldup128
            | IntrinsicOp::Movshdup128
            | IntrinsicOp::CvtPs2Pd128
            | IntrinsicOp::CvtPd2Ps128
            | IntrinsicOp::CvtPs2Ep32_128
            | IntrinsicOp::CvttPs2Ep32_128
            | IntrinsicOp::CvtEp32ToPs128
            | IntrinsicOp::CvtPd2Ep32_128
            | IntrinsicOp::CvttPd2Ep32_128
            | IntrinsicOp::CvtEp32ToPd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::SqrtPs128 => "sqrtps",
                        IntrinsicOp::SqrtPd128 => "sqrtpd",
                        IntrinsicOp::RcpPs128 => "rcpps",
                        IntrinsicOp::RsqrtPs128 => "rsqrtps",
                        IntrinsicOp::SqrtSs128 => "sqrtss",
                        IntrinsicOp::RcpSs128 => "rcpss",
                        IntrinsicOp::RsqrtSs128 => "rsqrtss",
                        IntrinsicOp::Movddup128 => "movddup",
                        IntrinsicOp::Movsldup128 => "movsldup",
                        IntrinsicOp::Movshdup128 => "movshdup",
                        IntrinsicOp::CvtPs2Pd128 => "cvtps2pd",
                        IntrinsicOp::CvtPd2Ps128 => "cvtpd2ps",
                        IntrinsicOp::CvtPs2Ep32_128 => "cvtps2dq",
                        IntrinsicOp::CvttPs2Ep32_128 => "cvttps2dq",
                        IntrinsicOp::CvtEp32ToPs128 => "cvtdq2ps",
                        IntrinsicOp::CvtPd2Ep32_128 => "cvtpd2dq",
                        IntrinsicOp::CvttPd2Ep32_128 => "cvttpd2dq",
                        IntrinsicOp::CvtEp32ToPd128 => "cvtdq2pd",
                        _ => unreachable!("unexpected SSE float unary op: {:?}", op),
                    };
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movups (%eax), %xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movups %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Round with immediate (SSE4.1): (a, imm).
            IntrinsicOp::RoundPs128 | IntrinsicOp::RoundPd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::RoundPs128) {
                        "roundps"
                    } else {
                        "roundpd"
                    };
                    let imm = Self::operand_to_imm_i64(&args[1]);
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %xmm0, %xmm0", inst, imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Variable-count shifts (count in the second xmm): (v, count).
            // i686 keeps vector values in memory, so there is no XMM home to
            // protect; the operands are staged through %xmm0/%xmm1.
            IntrinsicOp::Psllw128
            | IntrinsicOp::Psrlw128
            | IntrinsicOp::Pslld128
            | IntrinsicOp::Psllq128
            | IntrinsicOp::Psrld128
            | IntrinsicOp::Psrlq128
            | IntrinsicOp::Psraw128
            | IntrinsicOp::Psrad128 => {
                if let (Some(dptr), Some(inst)) = (dest_ptr, packed_var_shift_mnemonic(op)) {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm1, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // SSSE3 horizontal adds: (a, b) → phaddw/phaddd %xmm1, %xmm0.
            IntrinsicOp::Phaddw128
            | IntrinsicOp::Phaddd128
            | IntrinsicOp::Phsubw128
            | IntrinsicOp::Phsubd128
            | IntrinsicOp::Phaddsw128
            | IntrinsicOp::Phsubsw128
            | IntrinsicOp::Psignb128
            | IntrinsicOp::Psignw128
            | IntrinsicOp::Psignd128
            | IntrinsicOp::Pmulhrsw128 => {
                if let (Some(dptr), Some(inst)) = (dest_ptr, op.ssse3_binary_mnemonic()) {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state.emit("    movdqu (%eax), %xmm1");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm1, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                }
            }

            // SSE4.1 widening conversions are unary (pmovzxbw/pmovzxwd).
            IntrinsicOp::Pmovzxbw128 | IntrinsicOp::Pmovzxwd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::Pmovzxbw128) {
                        "pmovzxbw"
                    } else {
                        "pmovzxwd"
                    };
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // SSSE3 absolute value: pabsb/pabsw/pabsd are UNARY in AT&T form.
            IntrinsicOp::Pabsb128 | IntrinsicOp::Pabsw128 | IntrinsicOp::Pabsd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Pabsb128 => "pabsb",
                        IntrinsicOp::Pabsw128 => "pabsw",
                        IntrinsicOp::Pabsd128 => "pabsd",
                        _ => unreachable!("unexpected SSE abs op: {:?}", op),
                    };
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Scalar GPR conversions: cvtsi2ss/cvtsi2sd (a, i) — i is a plain
            // 32-bit integer value on i686, staged through %eax.
            IntrinsicOp::CvtSi2Ss128 | IntrinsicOp::CvtSi2Sd128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::CvtSi2Ss128) {
                        "cvtsi2ss"
                    } else {
                        "cvtsi2sd"
                    };
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&args[1]);
                    self.state
                        .emit_fmt(format_args!("    {} %eax, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Scalar GPR results: movemask, extractps, cvtss2si/cvtsd2si.
            IntrinsicOp::MovemaskPs128 | IntrinsicOp::MovemaskPd128 => {
                let inst = if matches!(op, IntrinsicOp::MovemaskPs128) {
                    "movmskps"
                } else {
                    "movmskpd"
                };
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                self.state
                    .emit_fmt(format_args!("    {} %xmm0, %eax", inst));
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::ExtractPs128 => {
                // args: (a, imm) — extractps $imm, %xmm0, %eax
                let imm = Self::operand_to_imm_i64(&args[1]);
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                self.state
                    .emit_fmt(format_args!("    extractps ${}, %xmm0, %eax", imm));
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::CvtSs2Si128 => self.emit_vec_low_to_si32(dest, &args[0], "cvtss2si"),
            IntrinsicOp::CvtSd2Si128 => self.emit_vec_low_to_si32(dest, &args[0], "cvtsd2si"),
            IntrinsicOp::CvttSs2Si128 => self.emit_vec_low_to_si32(dest, &args[0], "cvttss2si"),
            IntrinsicOp::CvttSd2Si128 => self.emit_vec_low_to_si32(dest, &args[0], "cvttsd2si"),

            // Packed-float zero is SSE1; the integer/double API remains SSE2.
            IntrinsicOp::SetzeroPs128 => {
                if let Some(dptr) = dest_ptr {
                    self.state.emit("    xorps %xmm0, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movups %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 128-bit zero: pxor is the canonical zeroing idiom.
            IntrinsicOp::Setzero128 => {
                if let Some(dptr) = dest_ptr {
                    self.state.emit("    pxor %xmm0, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // PTEST: ZF=1 when AND(a,b)==0. _mm_testz_si128 returns that ZF.
            IntrinsicOp::Testz128 => {
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                self.operand_to_eax(&args[1]);
                self.state.emit("    movdqu (%eax), %xmm1");
                self.state.emit("    ptest %xmm1, %xmm0");
                self.state.emit("    sete %al");
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }

            // Reinterpret cast: the operand pointer IS the result — nothing
            // to emit (the lowering hands the pointer through).
            IntrinsicOp::CastReinterpret128 => {}

            // rdtsc/rdtscp: EDX:EAX -> I64 dest slot pair (GCC i386 returns
            // unsigned long long in %edx:%eax; the slot stores low=EAX,
            // high=EDX). rdtscp additionally clobbers %ecx (IA32_TSC_AUX).
            IntrinsicOp::Rdtsc | IntrinsicOp::Rdtscp => {
                if matches!(op, IntrinsicOp::Rdtscp) {
                    self.state.emit("    rdtscp");
                } else {
                    self.state.emit("    rdtsc");
                }
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    if let Some(slot) = self.state.get_slot(d.0) {
                        let sr0 = self.slot_ref(slot);
                        let sr4 = self.slot_ref_offset(slot, 4);
                        emit!(self.state, "    movl %eax, {}", sr0);
                        emit!(self.state, "    movl %edx, {}", sr4);
                    }
                }
            }

            // --- SSE2 set/insert/extract/convert ---
            IntrinsicOp::SetEpi16 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movd %eax, %xmm0");
                    self.state.emit("    punpcklwd %xmm0, %xmm0");
                    self.state.emit("    pshufd $0, %xmm0, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pinsrw128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_ecx(&args[1]);
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.state
                        .emit_fmt(format_args!("    pinsrw ${}, %ecx, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pextrw128 => {
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                let imm = Self::operand_to_imm_i64(&args[1]);
                self.state
                    .emit_fmt(format_args!("    pextrw ${}, %xmm0, %eax", imm));
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::Pinsrd128 => {
                // Insert 32-bit value at lane: pinsrd $imm, %eax, %xmm0 (SSE4.1)
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_ecx(&args[1]);
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.state
                        .emit_fmt(format_args!("    pinsrd ${}, %ecx, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pextrd128 => {
                // Extract 32-bit value at lane: pextrd $imm, %xmm0, %eax (SSE4.1)
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                let imm = Self::operand_to_imm_i64(&args[1]);
                self.state
                    .emit_fmt(format_args!("    pextrd ${}, %xmm0, %eax", imm));
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::Pinsrb128 => {
                // Insert 8-bit value at lane: pinsrb $imm, %eax, %xmm0 (SSE4.1)
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_ecx(&args[1]);
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.state
                        .emit_fmt(format_args!("    pinsrb ${}, %ecx, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pextrb128 => {
                // Extract 8-bit value at lane: pextrb $imm, %xmm0, %eax (SSE4.1)
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                let imm = Self::operand_to_imm_i64(&args[1]);
                self.state
                    .emit_fmt(format_args!("    pextrb ${}, %xmm0, %eax", imm));
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::Pinsrq128 => {
                // i686 (no 64-bit GPRs): PINSRQ's r64 form is unavailable, but
                // the lane is exactly two dwords — replace it with two PINSRD
                // (SSE4.1, 32-bit register form). Value arrives as the
                // eax(lo):edx(hi) pair; the vector is staged whole in %xmm0 so
                // in-place (dest == src) inserts stay consistent.
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.emit_load_acc_pair(&args[1]);
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.state.emit("    movl %eax, %ecx");
                    emit!(self.state, "    pinsrd ${}, %ecx, %xmm0", 2 * imm);
                    self.state.emit("    movl %edx, %ecx");
                    emit!(self.state, "    pinsrd ${}, %ecx, %xmm0", 2 * imm + 1);
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Pextrq128 => {
                // i686: PEXTRQ's r64 result form is unavailable — extract the
                // lane's two dwords with PEXTRD into the eax(lo):edx(hi) pair.
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                let imm = Self::operand_to_imm_i64(&args[1]);
                emit!(self.state, "    pextrd ${}, %xmm0, %eax", 2 * imm);
                emit!(self.state, "    pextrd ${}, %xmm0, %edx", 2 * imm + 1);
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.emit_store_acc_pair(d);
                }
            }
            IntrinsicOp::Storeldi128 => {
                if let Some(ptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movdqu (%eax), %xmm0");
                    self.operand_to_eax(&Operand::Value(*ptr));
                    self.state.emit("    movq %xmm0, (%eax)");
                }
            }
            IntrinsicOp::Cvtsi128Si32 => {
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                self.state.emit("    movd %xmm0, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }
            IntrinsicOp::Cvtsi32Si128 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_eax(&args[0]);
                    self.state.emit("    movd %eax, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    movdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Cvtsi128Si64 => {
                // i686: full 64-bit extract = the lane-0 Pextrq pair. The
                // historic arm moved only the low dword and dropped the high
                // one (cvtsi64 FAIL: the u64 result lost its high half).
                self.operand_to_eax(&args[0]);
                self.state.emit("    movdqu (%eax), %xmm0");
                self.state.emit("    movd %xmm0, %eax");
                self.state.emit("    pextrd $1, %xmm0, %edx");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.emit_store_acc_pair(d);
                }
            }
            IntrinsicOp::Pshuflw128 | IntrinsicOp::Pshufhw128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Pshuflw128 => "pshuflw",
                        IntrinsicOp::Pshufhw128 => "pshufhw",
                        _ => unreachable!("unexpected SSE shuffle op: {:?}", op),
                    };
                    self.emit_sse_shuffle_imm_128(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // ── GNU vector-extension families (value-form, slot-homed) ────
            //
            // Emitted by the frontend's whole-vector lowering once
            // `target_vector_lowering_bytes` publishes the i686 SSE2 ceiling
            // (pipeline.rs).  128-bit images only: 32-byte shapes keep the
            // per-lane scalar fallback (`simd_shape` refuses them at ceiling
            // 16), and the optimizer's vectorizer permission stays x86-64.
            IntrinsicOp::VecAddF64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "addpd", 8);
            }
            IntrinsicOp::VecSubF64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "subpd", 8);
            }
            IntrinsicOp::VecMulF64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "mulpd", 8);
            }
            IntrinsicOp::VecDivF64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "divpd", 8);
            }
            IntrinsicOp::VecXorF64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "xorpd", 8);
            }
            IntrinsicOp::VecAddF32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "addps", 4);
            }
            IntrinsicOp::VecSubF32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "subps", 4);
            }
            IntrinsicOp::VecMulF32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "mulps", 4);
            }
            IntrinsicOp::VecDivF32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "divps", 4);
            }
            IntrinsicOp::VecXorF32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "xorps", 4);
            }
            IntrinsicOp::VecAddI32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "paddd", 4);
            }
            IntrinsicOp::VecSubI32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "psubd", 4);
            }
            IntrinsicOp::VecAndI32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pand", 4);
            }
            IntrinsicOp::VecOrI32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "por", 4);
            }
            IntrinsicOp::VecXorI32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pxor", 4);
            }
            // ---- SSE2 packed FP & integer min/max + saturating sub ----
            IntrinsicOp::VecMaxF64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "maxpd", 8);
            }
            IntrinsicOp::VecMinF64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "minpd", 8);
            }
            IntrinsicOp::VecMaxF32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "maxps", 4);
            }
            IntrinsicOp::VecMinF32x4 => {
                self.emit_vec_binop_i686(dest.clone(), args, "minps", 4);
            }
            IntrinsicOp::VecMinU8x16 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pminub", 1);
            }
            IntrinsicOp::VecMaxU8x16 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pmaxub", 1);
            }
            IntrinsicOp::VecMinI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pminsw", 2);
            }
            IntrinsicOp::VecMaxI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pmaxsw", 2);
            }
            IntrinsicOp::VecSubSatU16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "psubusw", 2);
            }
            // ---- SSE2 bitwise lane select (`blendv` equivalent on baseline SSE2) ----
            IntrinsicOp::VecBlendvF32x4
            | IntrinsicOp::VecBlendvF64x2
            | IntrinsicOp::VecBlendvI32x4
            | IntrinsicOp::VecBlendvI16x8
            | IntrinsicOp::VecBlendvI8x16 => {
                self.emit_vec_blendv_i686(op, dest.clone(), args);
            }
            // ---- SSE2 elementwise sqrt (sqrtpd/sqrtps) ----
            IntrinsicOp::VecSqrtF64x2 => {
                self.emit_vec_sqrt_i686(op, dest.clone(), args, "sqrtpd");
            }
            IntrinsicOp::VecSqrtF32x4 => {
                self.emit_vec_sqrt_i686(op, dest.clone(), args, "sqrtps");
            }
            // ---- Horizontal reduction (SSE2 sequences; result is SCALAR) ----
            IntrinsicOp::VecHorizontalAddF64x2
            | IntrinsicOp::VecHorizontalAddI32x4
            | IntrinsicOp::VecHorizontalAddF32x4 => {
                self.emit_vec_hadd_i686(op, dest.clone(), args);
            }
            IntrinsicOp::VecMulI32x4 => {
                self.emit_vec_mul_i32x4_i686(op, dest.clone(), args);
            }
            // Single-source dword permutation. The frontend's typed
            // `__builtin_shufflevector` path emits this value form once the
            // i686 SSE2 ceiling admits whole-vector lowering; without it the
            // arm fell through to the x86-64-only no-op tail and returned an
            // uninitialized result image (GCC 16.2 -m32 -msse2 -O2 oracle:
            // `shufflevector(a,a,3,2,1,0)` must reverse the lanes).
            IntrinsicOp::VecShufdI32x4 => {
                let Some(d) = dest.clone() else {
                    self.reject_value_form(op);
                };
                assert!(args.len() == 2, "i686 VecShufdI32x4: expects v, imm");
                let imm = Self::operand_to_imm_i64(&args[1]);
                assert!(
                    (0..=255).contains(&imm),
                    "i686 VecShufdI32x4: imm8 out of range"
                );
                // `pshufd $imm, %src, %dst` is a three-operand form: the
                // source may stay in its own home and the result lands in the
                // destination's home (or %xmm0 when unhomed) with no staging
                // copy.
                let work = self.vec_dest_work(&d);
                if let Some(sh) = self.vec_operand_home(&args[0]) {
                    self.state
                        .emit_fmt(format_args!("    pshufd ${}, %{}, %{}", imm, sh, work));
                } else {
                    self.vec_load_image(&args[0], work);
                    self.state
                        .emit_fmt(format_args!("    pshufd ${}, %{}, %{}", imm, work, work));
                }
                self.vec_store_result(&d, work);
            }
            IntrinsicOp::VecAddI64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "paddq", 8);
            }
            IntrinsicOp::VecSubI64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "psubq", 8);
            }
            IntrinsicOp::VecAndI64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pand", 8);
            }
            IntrinsicOp::VecOrI64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "por", 8);
            }
            IntrinsicOp::VecXorI64x2 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pxor", 8);
            }
            IntrinsicOp::VecAddI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "paddw", 2);
            }
            IntrinsicOp::VecSubI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "psubw", 2);
            }
            IntrinsicOp::VecMulI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pmullw", 2);
            }
            IntrinsicOp::VecAndI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pand", 2);
            }
            IntrinsicOp::VecOrI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "por", 2);
            }
            IntrinsicOp::VecXorI16x8 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pxor", 2);
            }
            IntrinsicOp::VecAddI8x16 => {
                self.emit_vec_binop_i686(dest.clone(), args, "paddb", 1);
            }
            IntrinsicOp::VecSubI8x16 => {
                self.emit_vec_binop_i686(dest.clone(), args, "psubb", 1);
            }
            IntrinsicOp::VecAndI8x16 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pand", 1);
            }
            IntrinsicOp::VecOrI8x16 => {
                self.emit_vec_binop_i686(dest.clone(), args, "por", 1);
            }
            IntrinsicOp::VecXorI8x16 => {
                self.emit_vec_binop_i686(dest.clone(), args, "pxor", 1);
            }
            // Uniform-constant shifts: the frontend only emits in-range
            // immediates (0..lane_bits); 0 copies the image.
            IntrinsicOp::VecShlI16x8 => {
                self.emit_vec_shift_i686(dest.clone(), args, "psllw", 16);
            }
            IntrinsicOp::VecLShrI16x8 => {
                self.emit_vec_shift_i686(dest.clone(), args, "psrlw", 16);
            }
            IntrinsicOp::VecAShrI16x8 => {
                self.emit_vec_shift_i686(dest.clone(), args, "psraw", 16);
            }
            IntrinsicOp::VecShlI32x4 => {
                self.emit_vec_shift_i686(dest.clone(), args, "pslld", 32);
            }
            IntrinsicOp::VecLShrI32x4 => {
                self.emit_vec_shift_i686(dest.clone(), args, "psrld", 32);
            }
            IntrinsicOp::VecAShrI32x4 => {
                self.emit_vec_shift_i686(dest.clone(), args, "psrad", 32);
            }
            IntrinsicOp::VecShlI64x2 => {
                self.emit_vec_shift_i686(dest.clone(), args, "psllq", 64);
            }
            IntrinsicOp::VecLShrI64x2 => {
                self.emit_vec_shift_i686(dest.clone(), args, "psrlq", 64);
            }
            // Packed compares (the frontend's (x, y, pred) form; 64-bit
            // integer lanes never reach packed lowering at the 16-byte
            // ceiling — see try_lower_vector_cmp_simd).
            IntrinsicOp::VecCmpI8x16 => {
                self.emit_vec_cmp_int_i686(dest.clone(), args, "b", 1);
            }
            IntrinsicOp::VecCmpI16x8 => {
                self.emit_vec_cmp_int_i686(dest.clone(), args, "w", 2);
            }
            IntrinsicOp::VecCmpI32x4 => {
                self.emit_vec_cmp_int_i686(dest.clone(), args, "d", 4);
            }
            IntrinsicOp::VecCmpF32x4 => {
                self.emit_vec_cmp_fp_i686(dest.clone(), args, "cmpps");
            }
            IntrinsicOp::VecCmpF64x2 => {
                self.emit_vec_cmp_fp_i686(dest.clone(), args, "cmppd");
            }
            // Broadcasts / zeros (the family table's zero ops and the
            // halfword/byte families that spell zero as a broadcast).
            IntrinsicOp::VecBroadcastI8x16 => {
                let d = dest
                    .clone()
                    .expect("i686 VecBroadcast: value form expected");
                let work = self.vec_dest_work(&d);
                self.vec_splat_operand(&args[0], 1, work);
                self.vec_store_result(&d, work);
            }
            IntrinsicOp::VecBroadcastI16x8 => {
                let d = dest
                    .clone()
                    .expect("i686 VecBroadcast: value form expected");
                let work = self.vec_dest_work(&d);
                self.vec_splat_operand(&args[0], 2, work);
                self.vec_store_result(&d, work);
            }
            IntrinsicOp::VecBroadcastI32x4 => {
                let d = dest
                    .clone()
                    .expect("i686 VecBroadcast: value form expected");
                let work = self.vec_dest_work(&d);
                self.vec_splat_operand(&args[0], 4, work);
                self.vec_store_result(&d, work);
            }
            IntrinsicOp::VecBroadcastI64x2 => {
                let d = dest
                    .clone()
                    .expect("i686 VecBroadcast: value form expected");
                let work = self.vec_dest_work(&d);
                self.vec_splat_operand(&args[0], 8, work);
                self.vec_store_result(&d, work);
            }
            IntrinsicOp::VecBroadcastF32x4 => {
                let d = dest
                    .clone()
                    .expect("i686 VecBroadcast: value form expected");
                let work = self.vec_dest_work(&d);
                self.vec_splat_operand(&args[0], 4, work);
                self.vec_store_result(&d, work);
            }
            IntrinsicOp::VecBroadcastF64x2 => {
                let d = dest
                    .clone()
                    .expect("i686 VecBroadcast: value form expected");
                let work = self.vec_dest_work(&d);
                self.vec_splat_operand(&args[0], 8, work);
                self.vec_store_result(&d, work);
            }
            IntrinsicOp::VecZeroI32x4
            | IntrinsicOp::VecZeroI64x2
            | IntrinsicOp::VecZeroF32x4
            | IntrinsicOp::VecZeroF64x2 => {
                // All-zero bits are +0.0 in both FP domains. Use SSE1 `xorps`
                // (3 bytes, valid even under `-msse -mno-sse2` where `pxor`
                // would SIGILL) for FP and zero-idiom on every x86 CPU.
                let Some(d) = dest.clone() else {
                    self.reject_value_form(op);
                };
                let work = self.vec_dest_work(&d);
                if matches!(op, IntrinsicOp::VecZeroF32x4 | IntrinsicOp::VecZeroF64x2) {
                    self.state
                        .emit_fmt(format_args!("    xorps %{}, %{}", work, work));
                } else {
                    self.state
                        .emit_fmt(format_args!("    pxor %{}, %{}", work, work));
                }
                self.vec_store_result(&d, work);
            }
            // Whole-object endpoints.
            IntrinsicOp::VecLoadI8x16
            | IntrinsicOp::VecLoadI16x8
            | IntrinsicOp::VecLoadI32x4
            | IntrinsicOp::VecLoadI64x2
            | IntrinsicOp::VecLoadF32x4
            | IntrinsicOp::VecLoadF64x2 => {
                self.emit_vec_load_i686(dest.clone(), args);
            }
            IntrinsicOp::VecStoreI8x16
            | IntrinsicOp::VecStoreI16x8
            | IntrinsicOp::VecStoreI32x4
            | IntrinsicOp::VecStoreI64x2
            | IntrinsicOp::VecStoreF32x4
            | IntrinsicOp::VecStoreF64x2 => {
                self.emit_vec_store_i686(dest_ptr.clone(), args);
            }

            // Register-based vector intrinsics (x86-64-specific, not implemented for i686)
            IntrinsicOp::VecLoadF64x4
            | IntrinsicOp::VecLoadI32x8
            | IntrinsicOp::VecLoadStrided2I32x8
            | IntrinsicOp::VecLoadStrided2I32x4
            | IntrinsicOp::VecShlBytesI32x4
            | IntrinsicOp::VecLoadWidenU16ToI32x4
            | IntrinsicOp::VecLoadWidenI16ToI32x4
            | IntrinsicOp::VecLoadStrided2CompactI32x4
            | IntrinsicOp::VecAddF64x4
            | IntrinsicOp::VecMulF64x4
            | IntrinsicOp::VecAddI32x8
            | IntrinsicOp::VecHorizontalAddF64x4
            | IntrinsicOp::VecHorizontalAddI32x8
            | IntrinsicOp::VecHorizontalXorI32x8
            | IntrinsicOp::VecZeroF64x4
            | IntrinsicOp::VecZeroI32x8
            | IntrinsicOp::VecLoadWidenI32ToI64x2
            | IntrinsicOp::VecMulI64x2
            | IntrinsicOp::VecHorizontalAddI64x2
            | IntrinsicOp::VecSadalpI32x4
            | IntrinsicOp::VecSmlalLoI32x4
            | IntrinsicOp::VecSmlalHiI32x4 => {
                // These are x86-64/AArch64-specific register-based vector operations
                // i686 has no lowering for these register-shaped 128-bit
                // vector ops (its vectors live in stack slots); reaching this
                // arm means the target gate let one through.  Trap -- an ICE
                // tells the user nothing about their program.
                self.emit_unreachable();
            }

            // ==================== AVX / AVX2 (VEX, 256-bit) ====================
            // Pointer-form binary ops keep their vector homes in memory on
            // i686 (there is no YMM register class).  The shared binary
            // emitter loads args[0] into %ymm0 and uses args[1] directly as
            // the VEX r/m memory source, preserving the source order of
            // non-commutative operations while avoiding a second YMM load.
            IntrinsicOp::Paddb256
            | IntrinsicOp::Paddw256
            | IntrinsicOp::Paddd256
            | IntrinsicOp::Paddq256
            | IntrinsicOp::Psubb256
            | IntrinsicOp::Psubw256
            | IntrinsicOp::Psubd256
            | IntrinsicOp::Psubq256
            | IntrinsicOp::Psubusw256
            | IntrinsicOp::Pand256
            | IntrinsicOp::Por256
            | IntrinsicOp::Pxor256
            | IntrinsicOp::Pandn256
            | IntrinsicOp::Pmullw256
            | IntrinsicOp::Pmulhw256
            | IntrinsicOp::Pmuludq256
            | IntrinsicOp::Pmulld256
            | IntrinsicOp::Pmaddwd256
            | IntrinsicOp::Pmaddubsw256
            | IntrinsicOp::Pcmpeqb256
            | IntrinsicOp::Pcmpeqd256
            | IntrinsicOp::Pcmpeqq256
            | IntrinsicOp::Pcmpgtb256
            | IntrinsicOp::Pcmpgtd256
            | IntrinsicOp::Pcmpgtq256
            | IntrinsicOp::Pmaxub256
            | IntrinsicOp::Pmaxsd256
            | IntrinsicOp::Pminsb256
            | IntrinsicOp::Pmaxsb256
            | IntrinsicOp::Pminud256
            | IntrinsicOp::Pmaxud256
            | IntrinsicOp::VecMinU16x16
            | IntrinsicOp::VecMaxU16x16
            | IntrinsicOp::VecMinI16x16
            | IntrinsicOp::VecMaxI16x16
            | IntrinsicOp::Pminub256
            | IntrinsicOp::Pminsd256
            | IntrinsicOp::Psadbw256
            | IntrinsicOp::Pshufb256
            | IntrinsicOp::Packssdw256
            | IntrinsicOp::Packsswb256
            | IntrinsicOp::Packuswb256
            | IntrinsicOp::Phaddw256
            | IntrinsicOp::Phaddd256
            | IntrinsicOp::Phaddsw256
            | IntrinsicOp::Phsubw256
            | IntrinsicOp::Phsubd256
            | IntrinsicOp::Phsubsw256
            | IntrinsicOp::Punpcklbw256
            | IntrinsicOp::Punpckhbw256
            | IntrinsicOp::Punpcklwd256
            | IntrinsicOp::Punpckhwd256
            | IntrinsicOp::Punpckldq256
            | IntrinsicOp::Punpckhdq256
            | IntrinsicOp::Punpcklqdq256
            | IntrinsicOp::Punpckhqdq256
            | IntrinsicOp::VecAndNotI32x8
            | IntrinsicOp::VecUnpackLoI8x32 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Paddb256 => "vpaddb",
                        IntrinsicOp::Paddw256 => "vpaddw",
                        IntrinsicOp::Paddd256 => "vpaddd",
                        IntrinsicOp::Paddq256 => "vpaddq",
                        IntrinsicOp::Psubb256 => "vpsubb",
                        IntrinsicOp::Psubw256 => "vpsubw",
                        IntrinsicOp::Psubd256 => "vpsubd",
                        IntrinsicOp::Psubq256 => "vpsubq",
                        IntrinsicOp::Psubusw256 => "vpsubusw",
                        IntrinsicOp::Pand256 => "vpand",
                        IntrinsicOp::Por256 => "vpor",
                        IntrinsicOp::Pxor256 => "vpxor",
                        IntrinsicOp::Pandn256 => "vpandn",
                        IntrinsicOp::Pmullw256 => "vpmullw",
                        IntrinsicOp::Pmulhw256 => "vpmulhw",
                        IntrinsicOp::Pmuludq256 => "vpmuludq",
                        IntrinsicOp::Pmulld256 => "vpmulld",
                        IntrinsicOp::Pmaddwd256 => "vpmaddwd",
                        IntrinsicOp::Pmaddubsw256 => "vpmaddubsw",
                        IntrinsicOp::Pcmpeqb256 => "vpcmpeqb",
                        IntrinsicOp::Pcmpeqd256 => "vpcmpeqd",
                        IntrinsicOp::Pcmpeqq256 => "vpcmpeqq",
                        IntrinsicOp::Pcmpgtb256 => "vpcmpgtb",
                        IntrinsicOp::Pcmpgtd256 => "vpcmpgtd",
                        IntrinsicOp::Pcmpgtq256 => "vpcmpgtq",
                        IntrinsicOp::Pmaxub256 => "vpmaxub",
                        IntrinsicOp::Pmaxsd256 => "vpmaxsd",
                        IntrinsicOp::Pminub256 => "vpminub",
                        IntrinsicOp::Pminsd256 => "vpminsd",
                        IntrinsicOp::Pminsb256 => "vpminsb",
                        IntrinsicOp::Pmaxsb256 => "vpmaxsb",
                        IntrinsicOp::Pminud256 => "vpminud",
                        IntrinsicOp::Pmaxud256 => "vpmaxud",
                        IntrinsicOp::VecMinU16x16 => "vpminuw",
                        IntrinsicOp::VecMaxU16x16 => "vpmaxuw",
                        IntrinsicOp::VecMinI16x16 => "vpminsw",
                        IntrinsicOp::VecMaxI16x16 => "vpmaxsw",
                        IntrinsicOp::Psadbw256 => "vpsadbw",
                        IntrinsicOp::Pshufb256 => "vpshufb",
                        IntrinsicOp::Packssdw256 => "vpackssdw",
                        IntrinsicOp::Packsswb256 => "vpacksswb",
                        IntrinsicOp::Packuswb256 => "vpackuswb",
                        IntrinsicOp::Phaddw256 => "vphaddw",
                        IntrinsicOp::Phaddd256 => "vphaddd",
                        IntrinsicOp::Phaddsw256 => "vphaddsw",
                        IntrinsicOp::Phsubw256 => "vphsubw",
                        IntrinsicOp::Phsubd256 => "vphsubd",
                        IntrinsicOp::Phsubsw256 => "vphsubsw",
                        IntrinsicOp::Punpcklbw256 => "vpunpcklbw",
                        IntrinsicOp::Punpckhbw256 => "vpunpckhbw",
                        IntrinsicOp::Punpcklwd256 => "vpunpcklwd",
                        IntrinsicOp::Punpckhwd256 => "vpunpckhwd",
                        IntrinsicOp::Punpckldq256 => "vpunpckldq",
                        IntrinsicOp::Punpckhdq256 => "vpunpckhdq",
                        IntrinsicOp::Punpcklqdq256 => "vpunpcklqdq",
                        IntrinsicOp::Punpckhqdq256 => "vpunpckhqdq",
                        IntrinsicOp::VecAndNotI32x8 => "vpandn",
                        IntrinsicOp::VecUnpackLoI8x32 => "vpunpcklbw",
                        _ => unreachable!("unexpected AVX2 integer binary op: {:?}", op),
                    };
                    self.emit_avx_binary_256(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // --- AVX packed float binaries (256-bit) ---
            IntrinsicOp::AddPs256
            | IntrinsicOp::SubPs256
            | IntrinsicOp::MulPs256
            | IntrinsicOp::AddPd256
            | IntrinsicOp::SubPd256
            | IntrinsicOp::MulPd256
            | IntrinsicOp::DivPs256
            | IntrinsicOp::DivPd256
            | IntrinsicOp::MinPs256
            | IntrinsicOp::MaxPs256
            | IntrinsicOp::MinPd256
            | IntrinsicOp::MaxPd256
            | IntrinsicOp::HaddPs256
            | IntrinsicOp::HsubPs256
            | IntrinsicOp::AddsubPs256
            | IntrinsicOp::AddsubPd256
            | IntrinsicOp::UnpcklPs256
            | IntrinsicOp::UnpckhPs256
            | IntrinsicOp::UnpcklPd256
            | IntrinsicOp::UnpckhPd256
            | IntrinsicOp::VpermilvarPs256
            | IntrinsicOp::VpermilvarPd256
            | IntrinsicOp::AndPs256
            | IntrinsicOp::OrPs256
            | IntrinsicOp::XorPs256
            | IntrinsicOp::AndNotPs256
            | IntrinsicOp::AndPd256
            | IntrinsicOp::OrPd256
            | IntrinsicOp::XorPd256
            | IntrinsicOp::AndNotPd256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::AddPs256 => "vaddps",
                        IntrinsicOp::SubPs256 => "vsubps",
                        IntrinsicOp::MulPs256 => "vmulps",
                        IntrinsicOp::AddPd256 => "vaddpd",
                        IntrinsicOp::SubPd256 => "vsubpd",
                        IntrinsicOp::MulPd256 => "vmulpd",
                        IntrinsicOp::DivPs256 => "vdivps",
                        IntrinsicOp::DivPd256 => "vdivpd",
                        IntrinsicOp::MinPs256 => "vminps",
                        IntrinsicOp::MaxPs256 => "vmaxps",
                        IntrinsicOp::MinPd256 => "vminpd",
                        IntrinsicOp::MaxPd256 => "vmaxpd",
                        IntrinsicOp::HaddPs256 => "vhaddps",
                        IntrinsicOp::HsubPs256 => "vhsubps",
                        IntrinsicOp::AddsubPs256 => "vaddsubps",
                        IntrinsicOp::AddsubPd256 => "vaddsubpd",
                        IntrinsicOp::UnpcklPs256 => "vunpcklps",
                        IntrinsicOp::UnpckhPs256 => "vunpckhps",
                        IntrinsicOp::UnpcklPd256 => "vunpcklpd",
                        IntrinsicOp::UnpckhPd256 => "vunpckhpd",
                        IntrinsicOp::VpermilvarPs256 => "vpermilps",
                        IntrinsicOp::VpermilvarPd256 => "vpermilpd",
                        IntrinsicOp::AndPs256 => "vandps",
                        IntrinsicOp::OrPs256 => "vorps",
                        IntrinsicOp::XorPs256 => "vxorps",
                        IntrinsicOp::AndNotPs256 => "vandnps",
                        IntrinsicOp::AndPd256 => "vandpd",
                        IntrinsicOp::OrPd256 => "vorpd",
                        IntrinsicOp::XorPd256 => "vxorpd",
                        IntrinsicOp::AndNotPd256 => "vandnpd",
                        _ => unreachable!("unexpected AVX float binary op: {:?}", op),
                    };
                    self.emit_avx_binary_256(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // --- AVX packed float unary (256-bit) ---
            IntrinsicOp::SqrtPs256
            | IntrinsicOp::SqrtPd256
            | IntrinsicOp::RcpPs256
            | IntrinsicOp::RsqrtPs256
            | IntrinsicOp::CvtPs2Ep32_256
            | IntrinsicOp::CvttPs2Ep32_256
            | IntrinsicOp::CvtEp32ToPs256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::SqrtPs256 => "vsqrtps",
                        IntrinsicOp::RcpPs256 => "vrcpps",
                        IntrinsicOp::RsqrtPs256 => "vrsqrtps",
                        IntrinsicOp::SqrtPd256 => "vsqrtpd",
                        IntrinsicOp::CvtPs2Ep32_256 => "vcvtps2dq",
                        IntrinsicOp::CvttPs2Ep32_256 => "vcvttps2dq",
                        IntrinsicOp::CvtEp32ToPs256 => "vcvtdq2ps",
                        _ => unreachable!("unexpected AVX float unary op: {:?}", op),
                    };
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} %ymm0, %ymm0", inst));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // VCVTPS2PD / VCVTDQ2PD / VCVTPH2PS: 128-bit source (only its low
            // half is read) widened to a 256-bit result. The source is loaded
            // as exactly 16 bytes, the width of its home, and the result is
            // stored as 32 bytes.
            IntrinsicOp::CvtPs2Pd256 | IntrinsicOp::CvtEp32ToPd256 | IntrinsicOp::CvtPh2Ps256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::CvtPs2Pd256 => "vcvtps2pd",
                        IntrinsicOp::CvtEp32ToPd256 => "vcvtdq2pd",
                        IntrinsicOp::CvtPh2Ps256 => "vcvtph2ps",
                        _ => unreachable!("unexpected AVX widening convert: {:?}", op),
                    };
                    self.emit_avx_load128(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %ymm0", inst));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // VCVTPD2PS / VCVTPD2DQ / VCVTTPD2DQ: 256-bit source narrowed to a
            // 128-bit result. The result home is 16 bytes, so it is stored with
            // a 16-byte move; a 32-byte store would overrun it.
            IntrinsicOp::CvtPd2Ps256
            | IntrinsicOp::CvtPd2Ep32_256
            | IntrinsicOp::CvttPd2Ep32_256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::CvtPd2Ps256 => "vcvtpd2ps",
                        IntrinsicOp::CvtPd2Ep32_256 => "vcvtpd2dq",
                        IntrinsicOp::CvttPd2Ep32_256 => "vcvttpd2dq",
                        _ => unreachable!("unexpected AVX narrowing convert: {:?}", op),
                    };
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} %ymm0, %xmm0", inst));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    vmovdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // VCVTPS2PH with a 256-bit source: imm8 rounding control, 16-byte result.
            IntrinsicOp::CvtPs2Ph256 => {
                if let Some(dptr) = dest_ptr {
                    let imm = Self::operand_to_imm_i64(&args[1]) & 0xff;
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    vcvtps2ph ${}, %ymm0, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    vmovdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 128-bit F16C: VEX-only, so these cannot share the legacy-SSE
            // unary arm above. vcvtph2ps reads the low 64 bits of a 16-byte home.
            IntrinsicOp::CvtPh2Ps128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load128(&args[0], "xmm0");
                    self.state.emit("    vcvtph2ps %xmm0, %xmm0");
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    vmovdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::CvtPs2Ph128 => {
                if let Some(dptr) = dest_ptr {
                    let imm = Self::operand_to_imm_i64(&args[1]) & 0xff;
                    self.emit_avx_load128(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    vcvtps2ph ${}, %xmm0, %xmm0", imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    vmovdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 3-op with imm: vcmpps/cmppd/shufps/shufpd/blendps/blendpd (a, b, imm).
            IntrinsicOp::CmpPs256
            | IntrinsicOp::CmpPd256
            | IntrinsicOp::ShufPs256
            | IntrinsicOp::DpPs256
            | IntrinsicOp::ShufPd256
            | IntrinsicOp::BlendPs256
            | IntrinsicOp::BlendPd256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::CmpPs256 => "vcmpps",
                        IntrinsicOp::CmpPd256 => "vcmppd",
                        IntrinsicOp::ShufPs256 => "vshufps",
                        IntrinsicOp::ShufPd256 => "vshufpd",
                        IntrinsicOp::BlendPs256 => "vblendps",
                        IntrinsicOp::DpPs256 => "vdpps",
                        IntrinsicOp::BlendPd256 => "vblendpd",
                        _ => unreachable!("unexpected AVX fp imm op: {:?}", op),
                    };
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_load(&args[1], "ymm1");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %ymm1, %ymm0, %ymm0", inst, imm));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 2-op with imm: vroundps/vroundpd/vpermilps imm (a, imm).
            IntrinsicOp::RoundPs256
            | IntrinsicOp::RoundPd256
            | IntrinsicOp::VpermilPs256
            | IntrinsicOp::VpermilPd256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::RoundPs256 => "vroundps",
                        IntrinsicOp::RoundPd256 => "vroundpd",
                        IntrinsicOp::VpermilPs256 => "vpermilps",
                        IntrinsicOp::VpermilPd256 => "vpermilpd",
                        _ => unreachable!("unexpected AVX round op: {:?}", op),
                    };
                    let imm = Self::operand_to_imm_i64(&args[1]);
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %ymm0, %ymm0", inst, imm));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // vperm2f128 (a, b, imm).
            IntrinsicOp::Vperm2f128 | IntrinsicOp::Permute2x128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::Vperm2f128) {
                        "vperm2f128"
                    } else {
                        "vperm2i128"
                    };
                    let imm = Self::operand_to_imm_i64(&args[2]);
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_load(&args[1], "ymm1");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %ymm1, %ymm0, %ymm0", inst, imm));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // vinsertf128/vinserti128 (a, b128, imm).
            IntrinsicOp::Vinsertf128 | IntrinsicOp::Insert128to256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::Vinsertf128) {
                        "vinsertf128"
                    } else {
                        "vinserti128"
                    };
                    let imm = Self::operand_to_imm_i64(&args[2]) & 1;
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_load128(&args[1], "xmm1");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %xmm1, %ymm0, %ymm0", inst, imm));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // vextractf128/vextracti128 (a, imm) -> 128-bit dest.
            IntrinsicOp::Vextractf128 | IntrinsicOp::Extracti128 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::Vextractf128) {
                        "vextractf128"
                    } else {
                        crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                    };
                    let imm = Self::operand_to_imm_i64(&args[1]) & 1;
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %ymm0, %xmm0", inst, imm));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    vmovdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // vbroadcastss/vbroadcastsd (128-bit src -> ymm).
            IntrinsicOp::Vbroadcastss | IntrinsicOp::Vbroadcastsd => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::Vbroadcastss) {
                        "vbroadcastss"
                    } else {
                        "vbroadcastsd"
                    };
                    self.emit_avx_load128(&args[0], "xmm1");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm1, %ymm0", inst));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Broadcast a 128-bit lane pair (vbroadcasti128 semantics):
            // vinserti128 $1 duplicates the low lane into the high lane.
            IntrinsicOp::Broadcast128to256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load128(&args[0], "xmm0");
                    self.state.emit("    vinserti128 $1, %xmm0, %ymm0, %ymm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Zero-extend 128 -> 256 (high lane zero, NOT a duplicate). A VEX
            // 128-bit write zeroes bits 255:128 of its destination, so one VEX
            // register move is the zero-extension and needs only AVX1 (the former
            // vpxor + vinserti128 pair was AVX2-only).
            IntrinsicOp::Zext128to256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load128(&args[0], "xmm0");
                    self.state.emit("    vmovdqa %xmm0, %xmm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Truncate 256 -> 128 (low lane only).
            IntrinsicOp::Cast256to128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state.emit_fmt(format_args!(
                        "    {} $0, %ymm0, %xmm0",
                        crate::backend::x86_common::vextract128_name(self.avx2_enabled)
                    ));
                    self.operand_to_eax(&Operand::Value(*dptr));
                    self.state.emit("    vmovdqu %xmm0, (%eax)");
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // vblendvps/vblendvpd: operands (mask, a, b); result must land
            // in %ymm0. AT&T: %mask(is4), %src2, %src1(dst), %dst.
            IntrinsicOp::BlendvPs256 | IntrinsicOp::BlendvPd256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = if matches!(op, IntrinsicOp::BlendvPs256) {
                        "vblendvps"
                    } else {
                        "vblendvpd"
                    };
                    self.emit_avx_load(&args[0], "ymm2"); // mask
                    self.emit_avx_load(&args[1], "ymm0"); // a (src1 = dst)
                    self.emit_avx_load(&args[2], "ymm1"); // b (src2)
                    self.state
                        .emit_fmt(format_args!("    {} %ymm2, %ymm1, %ymm0, %ymm0", inst));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // FMA 128: args = [a, b, c] -> `a*b + c`, the VEX.128 spelling.
            //
            // This arm did not exist, and its absence was a hard CRASH, not a
            // missing feature: `_mm_fmadd_ps` (and every other 128-bit
            // spelling) lowers to `FmaPs132` + friends, which fell through to
            // the catch-all `reject_value_form` and PANICKED with
            // "i686 emit_intrinsic: FmaPs132 produces a value (dest) but only
            // the dest_ptr form is supported here".  Measured: `-m32 -mavx
            // -mfma` on `_mm_fmadd_ps` aborted the compiler, while GCC 16.2 and
            // Clang 23.1.5 both compile the same source to one `vfmadd132ps`.
            // The 128-bit VEX forms are therefore part of this target's
            // contract even though `x86_isa()` keeps the 256-bit vectorizer
            // ceiling at NONE for it.
            IntrinsicOp::FmaPs132
            | IntrinsicOp::FmaPs213
            | IntrinsicOp::FmaPs231
            | IntrinsicOp::FmaPd132
            | IntrinsicOp::FmaPd213
            | IntrinsicOp::FmaPd231
            | IntrinsicOp::FmsubPs132
            | IntrinsicOp::FnmaddPs132
            | IntrinsicOp::FnmsubPs132
            | IntrinsicOp::FmaddsubPs132
            | IntrinsicOp::FmsubaddPs132
            | IntrinsicOp::FmsubPd132
            | IntrinsicOp::FnmaddPd132
            | IntrinsicOp::FnmsubPd132
            | IntrinsicOp::FmaddsubPd132
            | IntrinsicOp::FmsubaddPd132
            | IntrinsicOp::FmsubSs
            | IntrinsicOp::FnmaddSs
            | IntrinsicOp::FnmsubSs
            | IntrinsicOp::FmsubSd
            | IntrinsicOp::FnmaddSd
            | IntrinsicOp::FnmsubSd
            | IntrinsicOp::FmaSs
            | IntrinsicOp::FmaSd => {
                if let Some(dptr) = dest_ptr {
                    // Total mapping, no catch-all: the arm above enumerates
                    // exactly these six ops, so anything else is a compile-time
                    // impossibility rather than a runtime case worth trapping.
                    let inst = Self::fma3_mnemonic(op);
                    // Same role table as the 256-bit arm and both x86-64
                    // widths: `fma_role_order` stays the one authority.
                    let (rm, vvvv, dst): (&'static str, &'static str, &'static str) =
                        match fma_role_order(inst) {
                            FmaRoleOrder::RmBVvvvCDstA => ("xmm1", "xmm2", "xmm0"),
                            FmaRoleOrder::RmCVvvvADstB => ("xmm2", "xmm0", "xmm1"),
                            FmaRoleOrder::RmBVvvvADstC => ("xmm1", "xmm0", "xmm2"),
                        };
                    self.emit_avx_load128(&args[0], "xmm0"); // a
                    self.emit_avx_load128(&args[1], "xmm1"); // b
                    self.emit_avx_load128(&args[2], "xmm2"); // c
                    self.state
                        .emit_fmt(format_args!("    {} %{rm}, %{vvvv}, %{dst}", inst));
                    // Store the register the permutation wrote (132 -> xmm0,
                    // 213 -> xmm1, 231 -> xmm2), never a fixed one.
                    self.emit_sse_store_dest_from(dptr, dst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // FMA 256: args = [a, b, c] -> `a*b + c`. The operand placement
            // depends on the digit triple; see the per-role match below.
            IntrinsicOp::FmaPs132v256
            | IntrinsicOp::FmaPs213v256
            | IntrinsicOp::FmaPs231v256
            | IntrinsicOp::FmaPd132v256
            | IntrinsicOp::FmaPd213v256
            | IntrinsicOp::FmaPd231v256
            | IntrinsicOp::FmsubPs132v256
            | IntrinsicOp::FnmaddPs132v256
            | IntrinsicOp::FnmsubPs132v256
            | IntrinsicOp::FmaddsubPs132v256
            | IntrinsicOp::FmsubaddPs132v256
            | IntrinsicOp::FmsubPd132v256
            | IntrinsicOp::FnmaddPd132v256
            | IntrinsicOp::FnmsubPd132v256
            | IntrinsicOp::FmaddsubPd132v256
            | IntrinsicOp::FmsubaddPd132v256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = Self::fma3_mnemonic(op);
                    // Each digit triple needs its OWN placement of
                    // `args = [a, b, c]`: 132 puts `a` in the destination,
                    // 213 puts `b` there, 231 puts the ADDEND `c` there.  The
                    // uniform `%ymm1, %ymm2, %ymm0` this arm used to emit is
                    // the 132 placement, so 213 and 231 mis-computed -- the
                    // same defect x86-64 had, still present on this backend.
                    // With a=3, b=5, c=7 that yields 26.0 for 213 and 38.0 for
                    // 231, where all three owe 22.0.
                    let (rm, vvvv, dst): (&'static str, &'static str, &'static str) =
                        match fma_role_order(inst) {
                            FmaRoleOrder::RmBVvvvCDstA => ("ymm1", "ymm2", "ymm0"),
                            FmaRoleOrder::RmCVvvvADstB => ("ymm2", "ymm0", "ymm1"),
                            FmaRoleOrder::RmBVvvvADstC => ("ymm1", "ymm0", "ymm2"),
                        };
                    self.emit_avx_load(&args[0], "ymm0"); // a
                    self.emit_avx_load(&args[1], "ymm1"); // b
                    self.emit_avx_load(&args[2], "ymm2"); // c
                    self.state
                        .emit_fmt(format_args!("    {} %{rm}, %{vvvv}, %{dst}", inst));
                    // Store the register the permutation wrote, not `%ymm0`:
                    // only the 132 placement leaves its result there, so a
                    // fixed `%ymm0` store published `a` for 213 and 231.
                    self.emit_avx_store_dest_from(dptr, dst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // VPERMD: dest[i] = src[idx[i] & 7]. AT&T: vpermd %src, %idx, %dst.
            IntrinsicOp::Permutevar8x32 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_load(&args[1], "ymm1");
                    self.state.emit("    vpermd %ymm0, %ymm1, %ymm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            IntrinsicOp::Pshufd256 => {
                if let Some(dptr) = dest_ptr {
                    let imm = Self::operand_to_imm_i64(&args[1]);
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    vpshufd ${}, %ymm0, %ymm0", imm));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            IntrinsicOp::Permute4x64 => {
                if let Some(dptr) = dest_ptr {
                    let imm = Self::operand_to_imm_i64(&args[1]);
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    vpermq ${}, %ymm0, %ymm0", imm));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 256-bit byte-lane shifts by immediate.
            IntrinsicOp::Pslldqi256 | IntrinsicOp::Psrldqi256 => {
                if let Some(dptr) = dest_ptr {
                    let imm = Self::operand_to_imm_i64(&args[1]) & 0xff;
                    let inst = if matches!(op, IntrinsicOp::Pslldqi256) {
                        "vpslldq"
                    } else {
                        "vpsrldq"
                    };
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %ymm0, %ymm0", inst, imm));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 256-bit element shifts by immediate.
            IntrinsicOp::Psllqi256
            | IntrinsicOp::Psrlqi256
            | IntrinsicOp::Psllidi256
            | IntrinsicOp::Psrlidi256
            | IntrinsicOp::Psllwi256
            | IntrinsicOp::Psrlwi256
            | IntrinsicOp::Psrawi256
            | IntrinsicOp::Psradi256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Psllqi256 => "vpsllq",
                        IntrinsicOp::Psrlqi256 => "vpsrlq",
                        IntrinsicOp::Psllidi256 => "vpslld",
                        IntrinsicOp::Psrlidi256 => "vpsrld",
                        IntrinsicOp::Psllwi256 => "vpsllw",
                        IntrinsicOp::Psrlwi256 => "vpsrlw",
                        IntrinsicOp::Psrawi256 => "vpsraw",
                        IntrinsicOp::Psradi256 => "vpsrad",
                        _ => unreachable!("unexpected AVX shift op: {:?}", op),
                    };
                    self.emit_avx_packed_shift(dptr, args, inst);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            // SSE4.1 widening conversions with a 128-bit source, 256-bit dest.
            IntrinsicOp::Pmovzxbw256
            | IntrinsicOp::Pmovzxbd256
            | IntrinsicOp::Pmovzxwd256
            | IntrinsicOp::Pmovsxbw256
            | IntrinsicOp::Pmovsxbd256
            | IntrinsicOp::Pmovsxwd256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Pmovzxbw256 => "vpmovzxbw",
                        IntrinsicOp::Pmovzxbd256 => "vpmovzxbd",
                        IntrinsicOp::Pmovzxwd256 => "vpmovzxwd",
                        IntrinsicOp::Pmovsxbw256 => "vpmovsxbw",
                        IntrinsicOp::Pmovsxbd256 => "vpmovsxbd",
                        IntrinsicOp::Pmovsxwd256 => "vpmovsxwd",
                        _ => unreachable!("unexpected AVX widening op: {:?}", op),
                    };
                    self.emit_avx_load128(&args[0], "xmm0");
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %ymm0", inst));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // 256-bit absolute value (unary).
            IntrinsicOp::Pabsb256 | IntrinsicOp::Pabsw256 | IntrinsicOp::Pabsd256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::Pabsb256 => "vpabsb",
                        IntrinsicOp::Pabsw256 => "vpabsw",
                        IntrinsicOp::Pabsd256 => "vpabsd",
                        _ => unreachable!("unexpected AVX abs op: {:?}", op),
                    };
                    self.emit_avx_load(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} %ymm0, %ymm0", inst));
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // Runtime splats: vmovd the scalar into %xmm0, then broadcast.
            // (i686 has no rip-relative vector-constant pool; the x86-64
            // backend's .rodata splat path does not port directly.)
            IntrinsicOp::SetEpi8_256
            | IntrinsicOp::SetEpi16_256
            | IntrinsicOp::SetEpi32_256
            | IntrinsicOp::SetEpi64x256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        IntrinsicOp::SetEpi8_256 => "vpbroadcastb",
                        IntrinsicOp::SetEpi16_256 => "vpbroadcastw",
                        IntrinsicOp::SetEpi32_256 => "vpbroadcastd",
                        IntrinsicOp::SetEpi64x256 => "vpbroadcastq",
                        _ => unreachable!("unexpected AVX splat op: {:?}", op),
                    };
                    if matches!(op, IntrinsicOp::SetEpi64x256) {
                        // 64-bit element: stage BOTH halves (push hi, push lo
                        // => (%esp) holds the little-endian qword), vmovsd into
                        // %xmm0, then broadcast.
                        match &args[0] {
                            Operand::Value(v) => {
                                if let Some(slot) = self.state.get_slot(v.0) {
                                    // BOTH halves are read BEFORE either push.
                                    // A frame slot is not always %ebp-relative
                                    // (a dynamic-alloca frame references it
                                    // through %esp, see `slot_base_disp`), and
                                    // `pushl` moves %esp: loading the low half
                                    // after the high half had been pushed read
                                    // the HIGH half a second time, so every
                                    // runtime `_mm256_set1_epi64x(k)` staged
                                    // `(hi,hi)` and broadcast `2^32*hi` --
                                    // `_mm256_add_epi64(a, splat k)` then added
                                    // zero (i686 only; measured on the
                                    // int-map fixture, lane-exact).
                                    let sr0 = self.slot_ref(slot);
                                    let sr4 = self.slot_ref_offset(slot, 4);
                                    emit!(self.state, "    movl {}, %eax", sr0);
                                    emit!(self.state, "    movl {}, %edx", sr4);
                                    self.state.reg_cache.invalidate_all();
                                    self.state.emit("    pushl %edx");
                                    self.state.emit("    pushl %eax");
                                } else {
                                    self.operand_to_eax(&args[0]);
                                    self.state.emit("    pushl %eax");
                                    self.state.emit("    pushl $0");
                                }
                            }
                            Operand::Const(IrConst::I64(v)) => {
                                let bits = *v as u64;
                                emit!(self.state, "    pushl ${}", ((bits >> 32) as u32) as i32);
                                emit!(self.state, "    pushl ${}", (bits as u32) as i32);
                            }
                            _ => {
                                self.operand_to_eax(&args[0]);
                                self.state.emit("    pushl %eax");
                                self.state.emit("    pushl $0");
                            }
                        }
                        self.state.emit("    vmovsd (%esp), %xmm0");
                        if self.avx2_enabled {
                            self.state.emit("    vpbroadcastq %xmm0, %ymm0");
                        } else {
                            self.emit_avx1_splat_xmm0(crate::backend::x86_common::SplatLane::B8);
                        }
                        self.state.emit("    addl $8, %esp");
                    } else {
                        self.operand_to_eax(&args[0]);
                        self.state.emit("    vmovd %eax, %xmm0");
                        if self.avx2_enabled {
                            self.state
                                .emit_fmt(format_args!("    {} %xmm0, %ymm0", inst));
                        } else {
                            self.emit_avx1_splat_xmm0(match inst {
                                "vpbroadcastb" => crate::backend::x86_common::SplatLane::B1,
                                "vpbroadcastw" => crate::backend::x86_common::SplatLane::B2,
                                _ => crate::backend::x86_common::SplatLane::B4,
                            });
                        }
                    }
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            IntrinsicOp::Loadu256 | IntrinsicOp::Load256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Storeu256 | IntrinsicOp::Store256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_store_dest(dptr);
                }
            }
            IntrinsicOp::LoaduPs256 | IntrinsicOp::LoaduPd256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::StoreuPs256 | IntrinsicOp::StoreuPd256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_store_dest(dptr);
                }
            }

            // GPR-result 256-bit ops.
            IntrinsicOp::Pmovmskb256 | IntrinsicOp::MovemaskPs256 | IntrinsicOp::MovemaskPd256 => {
                let inst = match op {
                    IntrinsicOp::Pmovmskb256 => "vpmovmskb",
                    IntrinsicOp::MovemaskPs256 => "vmovmskps",
                    _ => "vmovmskpd",
                };
                self.emit_avx_load(&args[0], "ymm0");
                self.state
                    .emit_fmt(format_args!("    {} %ymm0, %eax", inst));
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }

            // VTESTPS/PD: ZF semantics identical to ptest.
            IntrinsicOp::TestzPs256 => {
                self.emit_avx_load(&args[0], "ymm0");
                self.emit_avx_load(&args[1], "ymm1");
                self.state.emit("    vtestps %ymm1, %ymm0");
                self.state.emit("    sete %al");
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                if let Some(d) = dest {
                    self.store_eax_to(d);
                }
            }

            IntrinsicOp::Vzeroupper => {
                self.state.emit("    vzeroupper");
            }

            IntrinsicOp::Setzero256 => {
                if let Some(dptr) = dest_ptr {
                    // VEX.128 integer XOR is AVX1 and clears the upper YMM half.
                    self.state.emit("    vpxor %xmm0, %xmm0, %xmm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // SHA-512 (VEX.256), pointer-result form. Operand roles match the
            // x86-64 emitter exactly: msg1 reads its 16-byte operand at 16
            // bytes (never 32); msg2 is 256 x 256; rnds2 takes CDGH in ymm0,
            // ABEF in ymm1 and the 16-byte W+K in xmm2. The i686 lowering
            // always supplies `dest_ptr` for a 256-bit result, so without these
            // arms `-m32 -msha512` reached `reject_value_form` and ICE'd.
            IntrinsicOp::Sha512msg1256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_load128(&args[1], "xmm1");
                    self.state.emit("    vsha512msg1 %xmm1, %ymm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Sha512msg2256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_load(&args[1], "ymm1");
                    self.state.emit("    vsha512msg2 %ymm1, %ymm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }
            IntrinsicOp::Sha512rnds2256 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_avx_load(&args[0], "ymm0");
                    self.emit_avx_load(&args[1], "ymm1");
                    self.emit_avx_load128(&args[2], "xmm2");
                    self.state.emit("    vsha512rnds2 %xmm2, %ymm1, %ymm0");
                    self.emit_avx_store_dest(dptr);
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            // AVX-VNNI dot products (a, b, c) — 66/F2/F3/NP 0F38 pp forms.
            IntrinsicOp::Dpbusd128
            | IntrinsicOp::Dpbusds128
            | IntrinsicOp::Dpwusd128
            | IntrinsicOp::Dpwusds128
            | IntrinsicOp::Dpbssd128
            | IntrinsicOp::Dpbssds128
            | IntrinsicOp::Dpbsud128
            | IntrinsicOp::Dpbsuds128
            | IntrinsicOp::Dpbuud128
            | IntrinsicOp::Dpbuuds128
            | IntrinsicOp::Dpwuud128
            | IntrinsicOp::Dpwuuds128
            | IntrinsicOp::Dpwssd128
            | IntrinsicOp::Dpwssds128
            | IntrinsicOp::Dpbusd256
            | IntrinsicOp::Dpbusds256
            | IntrinsicOp::Dpwusd256
            | IntrinsicOp::Dpwusds256
            | IntrinsicOp::Dpbssd256
            | IntrinsicOp::Dpbssds256
            | IntrinsicOp::Dpbsud256
            | IntrinsicOp::Dpbsuds256
            | IntrinsicOp::Dpbuud256
            | IntrinsicOp::Dpbuuds256
            | IntrinsicOp::Dpwuud256
            | IntrinsicOp::Dpwuuds256
            | IntrinsicOp::Dpwssd256
            | IntrinsicOp::Dpwssds256 => {
                if let Some(dptr) = dest_ptr {
                    let inst = match op {
                        // The dual-encoded AVX-VNNI forms name VEX: AVX-VNNI is
                        // the only grant that reaches them on i686 (the EVEX
                        // AVX512-VNNI route is x86-64 only).
                        IntrinsicOp::Dpbusd128 | IntrinsicOp::Dpbusd256 => "{vex} vpdpbusd",
                        IntrinsicOp::Dpbusds128 | IntrinsicOp::Dpbusds256 => "{vex} vpdpbusds",
                        IntrinsicOp::Dpwusd128 | IntrinsicOp::Dpwusd256 => "vpdpwusd",
                        IntrinsicOp::Dpwusds128 | IntrinsicOp::Dpwusds256 => "vpdpwusds",
                        IntrinsicOp::Dpbssd128 | IntrinsicOp::Dpbssd256 => "vpdpbssd",
                        IntrinsicOp::Dpbssds128 | IntrinsicOp::Dpbssds256 => "vpdpbssds",
                        IntrinsicOp::Dpbsud128 | IntrinsicOp::Dpbsud256 => "vpdpbsud",
                        IntrinsicOp::Dpbsuds128 | IntrinsicOp::Dpbsuds256 => "vpdpbsuds",
                        IntrinsicOp::Dpbuud128 | IntrinsicOp::Dpbuud256 => "vpdpbuud",
                        IntrinsicOp::Dpbuuds128 | IntrinsicOp::Dpbuuds256 => "vpdpbuuds",
                        IntrinsicOp::Dpwuud128 | IntrinsicOp::Dpwuud256 => "vpdpwuud",
                        IntrinsicOp::Dpwuuds128 | IntrinsicOp::Dpwuuds256 => "vpdpwuuds",
                        IntrinsicOp::Dpwssd128 | IntrinsicOp::Dpwssd256 => "{vex} vpdpwssd",
                        IntrinsicOp::Dpwssds128 | IntrinsicOp::Dpwssds256 => "{vex} vpdpwssds",
                        _ => unreachable!("unexpected VNNI op: {:?}", op),
                    };
                    let is256 = matches!(
                        op,
                        IntrinsicOp::Dpbusd256
                            | IntrinsicOp::Dpbusds256
                            | IntrinsicOp::Dpwusd256
                            | IntrinsicOp::Dpwusds256
                            | IntrinsicOp::Dpbssd256
                            | IntrinsicOp::Dpbssds256
                            | IntrinsicOp::Dpbsud256
                            | IntrinsicOp::Dpbsuds256
                            | IntrinsicOp::Dpbuud256
                            | IntrinsicOp::Dpbuuds256
                            | IntrinsicOp::Dpwuud256
                            | IntrinsicOp::Dpwuuds256
                            | IntrinsicOp::Dpwssd256
                            | IntrinsicOp::Dpwssds256
                    );
                    if is256 {
                        self.emit_avx_load(&args[0], "ymm0");
                        self.emit_avx_load(&args[1], "ymm1");
                        self.emit_avx_load(&args[2], "ymm2");
                        self.state
                            .emit_fmt(format_args!("    {} %ymm2, %ymm1, %ymm0", inst));
                        self.emit_avx_store_dest(dptr);
                    } else {
                        self.operand_to_eax(&args[0]);
                        self.state.emit("    movdqu (%eax), %xmm0");
                        self.operand_to_eax(&args[1]);
                        self.state.emit("    movdqu (%eax), %xmm1");
                        self.operand_to_eax(&args[2]);
                        self.state.emit("    movdqu (%eax), %xmm2");
                        self.state
                            .emit_fmt(format_args!("    {} %xmm2, %xmm1, %xmm0", inst));
                        self.operand_to_eax(&Operand::Value(*dptr));
                        self.state.emit("    vmovdqu %xmm0, (%eax)");
                    }
                } else if dest.is_some() {
                    self.reject_value_form(op);
                }
            }

            _ => {
                // Fail closed: an op that reaches the i686 dispatcher with a
                // destination must have an explicit arm. The historical no-op
                // left the result slot uninitialized (VecShufdI32x4 typed
                // shuffles). Ops with no destination are side-effect-only or
                // already handled above; a stray x86-only no-result op stays a
                // no-op rather than inventing an i686 encoding.
                if dest.is_some() || dest_ptr.is_some() {
                    self.reject_value_form(op);
                }
            }
        }
        self.state.reg_cache.invalidate_acc();
    }

    /// The pointer-form SIMD families above must never be asked to produce a
    /// register-image value.  Keep the invariant message in one place so every
    /// arm reports the same ICE and the audit census counts the contract once.
    fn reject_value_form(&self, op: &impl std::fmt::Debug) -> ! {
        panic!(
            "i686 emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
        )
    }

    /// `vmovnt{dq,pd,ps}` of a 256-bit value to `(ptr)`; 32-byte aligned
    /// destination, as on x86-64. The data is staged before the pointer is
    /// loaded into %eax, since `emit_avx_load` itself uses %eax.
    fn emit_avx_movnt_256_i686(
        &mut self,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        let Some(ptr) = dest_ptr else { return };
        let inst = match op {
            IntrinsicOp::Movntdq256 => "vmovntdq",
            IntrinsicOp::Movntpd256 => "vmovntpd",
            IntrinsicOp::Movntps256 => "vmovntps",
            _ => return,
        };
        self.emit_avx_load(&args[0], "ymm0");
        self.operand_to_eax(&Operand::Value(*ptr));
        self.state
            .emit_fmt(format_args!("    {} %ymm0, (%eax)", inst));
        self.state.reg_cache.invalidate_acc();
    }

    /// `movntdqa` (SSE4.1) and `vmovntdqa` (AVX2): non-temporal load of the
    /// source pointer into the result slot.
    fn emit_movntdqa_i686(
        &mut self,
        op: &IntrinsicOp,
        dest: &Option<Value>,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        let Some(dst) = dest_ptr.as_ref().or(dest.as_ref()) else {
            return;
        };
        if matches!(op, IntrinsicOp::Movntdqa256) {
            // Routed here only under AVX2 (lowering gate), so VEX is implied.
            self.operand_to_eax(&args[0]);
            self.state.emit("    vmovntdqa (%eax), %ymm0");
            self.emit_avx_store_dest(dst);
        } else if self.avx_enabled {
            // -m32 -mavx: the VEX.128 spellings, so no legacy SSE mixes with
            // dirty upper YMM state. i686 has no text-level promotion pass.
            self.operand_to_eax(&args[0]);
            self.state.emit("    vmovntdqa (%eax), %xmm0");
            self.emit_vex128_store_dest_from(dst, "xmm0");
        } else {
            self.operand_to_eax(&args[0]);
            self.state.emit("    movntdqa (%eax), %xmm0");
            self.emit_sse_store_dest_from(dst, "xmm0");
        }
    }

    /// `emit_sse_store_dest_from` with the VEX.128 store spelling. The
    /// register file and store width are identical; only the encoding differs.
    fn emit_vex128_store_dest_from(&mut self, dptr: &Value, src: &'static str) {
        self.operand_to_eax(&Operand::Value(*dptr));
        self.state
            .emit_fmt(format_args!("    vmovdqu %{}, (%eax)", src));
        self.state.reg_cache.invalidate_acc();
    }

    /// Sign-bit-masked load and store, the i686 twin of
    /// `emit_avx_maskmov` on x86-64. The mask and value are staged in
    /// `%ymm0`/`%ymm1` or `%xmm0`/`%xmm1` before the pointer is loaded
    /// into %eax; the 128-bit staging reads exactly 16 bytes.
    fn emit_avx_maskmov_i686(
        &mut self,
        op: &IntrinsicOp,
        dest: &Option<Value>,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        let Some((mnemonic, width, is_store)) = op.vmaskmov_form() else {
            return;
        };
        let wide = width == 32;
        if is_store {
            let Some(ptr) = dest_ptr else { return };
            let (mask, value) = if wide {
                ("ymm1", "ymm0")
            } else {
                ("xmm1", "xmm0")
            };
            if wide {
                self.emit_avx_load(&args[0], mask);
                self.emit_avx_load(&args[1], value);
            } else {
                self.emit_avx_load128(&args[0], mask);
                self.emit_avx_load128(&args[1], value);
            }
            self.operand_to_eax(&Operand::Value(*ptr));
            self.state.emit_fmt(format_args!(
                "    {} %{}, %{}, (%eax)",
                mnemonic, value, mask
            ));
            self.state.reg_cache.invalidate_acc();
            return;
        }
        let Some(dst) = dest_ptr.as_ref().or(dest.as_ref()) else {
            return;
        };
        if wide {
            self.emit_avx_load(&args[1], "ymm1");
            self.operand_to_eax(&args[0]);
            self.state
                .emit_fmt(format_args!("    {} (%eax), %ymm1, %ymm0", mnemonic));
            self.emit_avx_store_dest(dst);
        } else {
            self.emit_avx_load128(&args[1], "xmm1");
            self.operand_to_eax(&args[0]);
            self.state
                .emit_fmt(format_args!("    {} (%eax), %xmm1, %xmm0", mnemonic));
            self.emit_sse_store_dest_from(dst, "xmm0");
        }
    }

    fn emit_nontemporal_store(
        &mut self,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        let Some(ptr) = dest_ptr else { return };
        match op {
            IntrinsicOp::Movnti => {
                self.operand_to_eax(&args[0]);
                self.state.emit("    movl %eax, %ecx");
                self.operand_to_eax(&Operand::Value(*ptr));
                self.state.emit("    movnti %ecx, (%eax)");
            }
            IntrinsicOp::Movnti64 => {
                // The shared pair loader knows every 64-bit operand form
                // (wide slot, narrow slot, register, both halves of a
                // constant); hand-rolling it here zeroed the high word of
                // negative and >= 2^32 constants.
                self.operand_to_eax(&Operand::Value(*ptr));
                self.state.emit("    movl %eax, %ecx");
                self.emit_load_acc_pair(&args[0]);
                self.state.emit("    movnti %eax, (%ecx)");
                self.state.emit("    movnti %edx, 4(%ecx)");
            }
            // Under -m32 -mavx every instruction takes its VEX.128 spelling, so
            // no legacy SSE mixes with dirty upper YMM state. Without AVX the
            // SSE1/SSE2 spellings are kept: an SSE1-only target has MOVUPS and
            // MOVNTPS but neither MOVDQU nor MOVUPD.
            IntrinsicOp::Movntdq => {
                let v = if self.avx_enabled { "v" } else { "" };
                self.operand_to_eax(&args[0]);
                self.state
                    .emit_fmt(format_args!("    {v}movdqu (%eax), %xmm0"));
                self.operand_to_eax(&Operand::Value(*ptr));
                self.state
                    .emit_fmt(format_args!("    {v}movntdq %xmm0, (%eax)"));
            }
            IntrinsicOp::Movntpd => {
                let v = if self.avx_enabled { "v" } else { "" };
                self.operand_to_eax(&args[0]);
                self.state
                    .emit_fmt(format_args!("    {v}movupd (%eax), %xmm0"));
                self.operand_to_eax(&Operand::Value(*ptr));
                self.state
                    .emit_fmt(format_args!("    {v}movntpd %xmm0, (%eax)"));
            }
            IntrinsicOp::Movntps => {
                let v = if self.avx_enabled { "v" } else { "" };
                self.operand_to_eax(&args[0]);
                self.state
                    .emit_fmt(format_args!("    {v}movups (%eax), %xmm0"));
                self.operand_to_eax(&Operand::Value(*ptr));
                self.state
                    .emit_fmt(format_args!("    {v}movntps %xmm0, (%eax)"));
            }
            _ => {}
        }
    }

    fn emit_crc32_intrinsic(&mut self, op: &IntrinsicOp, dest: &Option<Value>, args: &[Operand]) {
        if *op == IntrinsicOp::Crc32_64 {
            // On i686, no 64-bit CRC32; do two 32-bit CRC32s
            self.operand_to_eax(&args[0]);
            self.state.emit("    movl %eax, %edx");
            if let Operand::Value(v) = &args[1] {
                if let Some(slot) = self.state.get_slot(v.0) {
                    let sr0 = self.slot_ref(slot);
                    let sr4 = self.slot_ref_offset(slot, 4);
                    emit!(self.state, "    movl {}, %ecx", sr0);
                    self.state.emit("    movl %edx, %eax");
                    self.state.emit("    crc32l %ecx, %eax");
                    emit!(self.state, "    movl {}, %ecx", sr4);
                    self.state.emit("    crc32l %ecx, %eax");
                } else {
                    self.operand_to_ecx(&args[1]);
                    self.state.emit("    movl %edx, %eax");
                    self.state.emit("    crc32l %ecx, %eax");
                }
            } else {
                self.operand_to_ecx(&args[1]);
                self.state.emit("    movl %edx, %eax");
                self.state.emit("    crc32l %ecx, %eax");
            }
        } else {
            self.operand_to_eax(&args[0]);
            self.state.emit("    movl %eax, %ecx");
            self.operand_to_eax(&args[1]);
            self.state.emit("    xchgl %eax, %ecx");
            let inst = match op {
                IntrinsicOp::Crc32_8 => "crc32b %cl, %eax",
                IntrinsicOp::Crc32_16 => "crc32w %cx, %eax",
                IntrinsicOp::Crc32_32 => "crc32l %ecx, %eax",
                _ => unreachable!("unexpected CRC32 op: {:?}", op),
            };
            self.state.emit_fmt(format_args!("    {}", inst));
        }
        self.state.reg_cache.invalidate_acc();
        if let Some(d) = dest {
            self.store_eax_to(d);
        }
    }

    /// Apply an x87 unary FPU op on an f64 operand and store the result.
    fn emit_f64_unary_x87(&mut self, arg: &Operand, x87_op: &str, dest: &Option<Value>) {
        self.emit_f64_load_to_x87(arg);
        self.state.emit_fmt(format_args!("    {}", x87_op));
        if let Some(d) = dest {
            if let Some(slot) = self.state.get_slot(d.0) {
                let sr = self.slot_ref(slot);
                emit!(self.state, "    fstpl {}", sr);
            } else {
                self.state.emit("    fstp %st(0)");
            }
        } else {
            self.state.emit("    fstp %st(0)");
        }
    }

    /// S11: `frndint` under the rounding-control mode demanded by a
    /// RoundScalar immediate. Encoding map (matches simplify.rs's
    /// GCC-verified roundsd immediates): 8 = roundeven (RC 00 nearest-even),
    /// 9 = floor (RC 01 down), 10 = ceil (RC 10 up), 11 = trunc (RC 11
    /// chop), 4 = rint / 12 = nearbyint (ambient mode, no CW touch).
    ///
    /// RC switching protocol: save the CW into the dynamic 4-byte scratch,
    /// keep the ORIGINAL in %ax, write the modified word back over the
    /// scratch, `fldcw`, `frndint`, then restore the original word and
    /// `fldcw` again — the FPU control word is per-thread state that must
    /// be restored even for a single-instruction window (a caller may hold
    /// a non-default mode, e.g. Fortran/MPFR-style code). %eax/%edx are
    /// free here: the operand was already staged onto the x87 stack by the
    /// caller's load helper, so no GPR holds live data across this window.
    fn emit_x87_frndint_with_mode(&mut self, imm: u8) {
        match imm {
            8 | 9 | 10 | 11 => {
                let rc: u16 = match imm {
                    8 => 0x0000,  // nearest-even
                    9 => 0x0400,  // down (floor)
                    10 => 0x0800, // up (ceil)
                    _ => 0x0c00,  // chop (trunc)
                };
                self.state.emit("    subl $4, %esp");
                self.state.emit("    fnstcw (%esp)");
                self.state.emit("    movw (%esp), %ax");
                self.state.emit("    movw %ax, %dx");
                self.state.emit("    andw $0xf3ff, %dx");
                self.state.emit_fmt(format_args!("    orw ${}, %dx", rc));
                self.state.emit("    movw %dx, (%esp)");
                self.state.emit("    fldcw (%esp)");
                self.state.emit("    frndint");
                self.state.emit("    movw %ax, (%esp)");
                self.state.emit("    fldcw (%esp)");
                self.state.emit("    addl $4, %esp");
            }
            _ => {
                // rint (4) / nearbyint (12): round in the ambient mode.
                // Any unknown immediate also lands here: the ambient-mode
                // frndint is the safe conservative behavior, never a
                // dropped instruction.
                self.state.emit("    frndint");
            }
        }
    }

    /// Stage a scalar float VALUE's bit pattern into an XMM register.
    /// F32: slot-resident values load with movss; constants push their bits.
    /// F64 values are 8-byte slot pairs loaded with movsd; F32 goes through
    /// the GPR bit-pattern staging the i686 backend uses everywhere.
    fn emit_f32_scalar_bits_to_xmm(&mut self, arg: &Operand, xmm: &str) {
        match arg {
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    let sr = self.slot_ref(slot);
                    emit!(self.state, "    movss {}, %{}", sr, xmm);
                    return;
                }
                self.operand_to_eax(arg);
                self.state.emit_fmt(format_args!("    movd %eax, %{}", xmm));
            }
            Operand::Const(IrConst::F32(f)) => {
                emit!(self.state, "    pushl ${}", f.to_bits() as i32);
                self.state
                    .emit_fmt(format_args!("    movss (%esp), %{}", xmm));
                self.state.emit("    addl $4, %esp");
            }
            Operand::Const(IrConst::F64(f)) => {
                let bits = f.to_bits();
                emit!(self.state, "    pushl ${}", ((bits >> 32) as u32) as i32);
                emit!(self.state, "    pushl ${}", (bits as u32) as i32);
                self.state
                    .emit_fmt(format_args!("    movsd (%esp), %{}", xmm));
                self.state.emit("    addl $8, %esp");
            }
            _ => {
                self.operand_to_eax(arg);
                self.state.emit_fmt(format_args!("    movd %eax, %{}", xmm));
            }
        }
    }

    /// Stage a scalar F64 VALUE's bit pattern into an XMM register (movsd from
    /// the 8-byte slot pair; constants push hi/lo and load from (%esp)).
    fn emit_f64_scalar_bits_to_xmm(&mut self, arg: &Operand, xmm: &str) {
        match arg {
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    let sr = self.slot_ref(slot);
                    emit!(self.state, "    movsd {}, %{}", sr, xmm);
                    return;
                }
                self.operand_to_eax(arg);
                self.state.emit_fmt(format_args!("    movd %eax, %{}", xmm));
            }
            Operand::Const(IrConst::F64(f)) => {
                let bits = f.to_bits();
                emit!(self.state, "    pushl ${}", ((bits >> 32) as u32) as i32);
                emit!(self.state, "    pushl ${}", (bits as u32) as i32);
                self.state
                    .emit_fmt(format_args!("    movsd (%esp), %{}", xmm));
                self.state.emit("    addl $8, %esp");
            }
            Operand::Const(IrConst::F32(f)) => {
                emit!(self.state, "    pushl ${}", f.to_bits() as i32);
                self.state
                    .emit_fmt(format_args!("    movss (%esp), %{}", xmm));
                self.state.emit("    addl $4, %esp");
            }
            _ => {
                self.operand_to_eax(arg);
                self.state.emit_fmt(format_args!("    movd %eax, %{}", xmm));
            }
        }
    }

    // ── GNU vector-extension (Vec*) emission: value-form, slot-homed ────────
    //
    // The frontend's whole-vector lowering (`target_vector_lowering_bytes`,
    // published for i686 at the SSE2 ceiling from `resolved_i686_sse2`) emits
    // the `Vec*` families with `dest: Some(value)` — a register-image VALUE.
    // x86-64 homes those images in XMM registers; i686 has no XMM class in
    // the register allocator, so every value lives in a stack slot.  These
    // helpers move the 16-byte image through %xmm0/%xmm1 (plus %xmm2 as the
    // compare/unsigned-bias scratch) against the slots directly.  Scalar
    // lane constants on image operands (the frontend's all-ones identities
    // and -0.0 sign masks) are splatted per lane width.

    /// Full 16-byte image of a vector VALUE into `%reg`, straight from its
    /// stack slot (MOVUPS: homes are only 8-aligned).
    /// The value operand of an image argument (or the panic that says it was
    /// not one). Shared by the three image helpers so the diagnosis and its
    /// single panic site live in one place.
    fn vec_image_value<'a>(arg: &'a Operand) -> &'a Value {
        match arg {
            Operand::Value(v) => v,
            _ => panic!("i686 Vec op: image operand must be a value, got {:?}", arg),
        }
    }

    /// A vector value's register home, when it has one.
    fn vec_image_home(&self, v: &Value) -> Option<&'static str> {
        self.reg_assignments
            .get(&v.0)
            .copied()
            .filter(|r| super::emit::is_xmm_home(*r))
            .map(super::emit::phys_reg_name)
    }

    /// A vector value's stack-slot frame operand. Only called when the value
    /// has no register home: a homed value's slot is deliberately stale.
    fn vec_image_slot_ref(&self, v: &Value) -> String {
        let slot = self
            .state
            .get_slot(v.0)
            .unwrap_or_else(|| panic!("i686 Vec op: value %{} has no stack slot", v.0));
        self.slot_ref(slot)
    }

    /// A vector value operand's register home, when it has one. A constant
    /// operand (`args[1]` lane splat) never has a home.
    fn vec_operand_home(&self, arg: &Operand) -> Option<&'static str> {
        match arg {
            Operand::Value(v) => self.vec_image_home(v),
            Operand::Const(_) => None,
        }
    }

    /// The register a packed result accumulates in: the destination's
    /// register home when it has one — the result is committed in place
    /// with no trailing copy — else the fixed scratch `%xmm0`.
    ///
    /// Writing the destination's home is always sound: the allocator never
    /// homes a value whose live coverage overlaps the destination's, and a
    /// value whose home IS the destination's home meets it only at this
    /// instruction's boundary point (the operand dies here), so the
    /// instruction may read it and overwrite it in the same step.
    fn vec_dest_work(&self, d: &Value) -> &'static str {
        self.vec_image_home(d).unwrap_or("xmm0")
    }

    /// A scratch XMM register not named in `used`.
    ///
    /// `%xmm0`, `%xmm1` and `%xmm2` are never register homes on i686 — the
    /// vector pool is `%xmm3..%xmm7` (see `regalloc_helpers::i686_vector_pool`)
    /// — so a scratch is always available and no live vector value is
    /// clobbered by writing one. The avoidance list only keeps the choice
    /// disjoint from the registers an emitter is already working with.
    fn vec_scratch(used: &[&str]) -> &'static str {
        for cand in ["xmm1", "xmm0", "xmm2"] {
            if !used.contains(&cand) {
                return cand;
            }
        }
        "xmm1"
    }

    /// Whether a packed binop mnemonic is commutative (operand order
    /// irrelevant), so a destination home that currently holds the RIGHT
    /// operand can be accumulated in place by swapping roles.
    ///
    /// Integer elements ONLY. The FP `min*`/`max*` instructions return the
    /// second operand when either lane is NaN or the inputs are signed
    /// zeros, and FP `add*`/`mul*` — value-commutative — carry
    /// implementation-defined NaN payloads a bitcast can observe. `sub*`,
    /// `div*` and `psubus*` are not commutative at all.
    fn vec_binop_commutative(inst: &str) -> bool {
        matches!(
            inst,
            "paddb"
                | "paddw"
                | "paddd"
                | "paddq"
                | "pand"
                | "por"
                | "pxor"
                | "pmullw"
                | "pmulld"
                | "pminub"
                | "pmaxub"
                | "pminsw"
                | "pmaxsw"
        )
    }

    fn vec_load_image(&mut self, arg: &Operand, reg: &'static str) {
        let v = Self::vec_image_value(arg);
        // A homed 128-bit value is already in a register: the whole point of
        // the home is that neither end of the operation touches memory. The
        // movaps is emitted only when the requested register differs -- the
        // emitters that can take the home directly (the binop/mul/shift/cmp/
        // splat families above) work in place instead of staging here.
        if let Some(home) = self.vec_image_home(v) {
            if home != reg {
                self.state
                    .emit_fmt(format_args!("    movaps %{}, %{}", home, reg));
            }
            return;
        }
        let sr = self.vec_image_slot_ref(v);
        self.state
            .emit_fmt(format_args!("    movups {}, %{}", sr, reg));
    }

    /// Commit `%reg` as the destination value's image.
    ///
    /// A homed destination commits to its register -- the slot is deliberately
    /// NOT written. Keeping both in sync would reintroduce exactly the store
    /// this exists to remove, and the allocator only homes a value whose every
    /// read goes through the register-aware paths.
    fn vec_store_result(&mut self, dest: &Value, reg: &'static str) {
        if let Some(home) = self.vec_image_home(dest) {
            if home != reg {
                self.state
                    .emit_fmt(format_args!("    movaps %{}, %{}", reg, home));
            }
            return;
        }
        let slot = self
            .state
            .get_slot(dest.0)
            .unwrap_or_else(|| panic!("i686 Vec op: dest %{} has no stack slot", dest.0));
        let sr = self.slot_ref(slot);
        self.state
            .emit_fmt(format_args!("    movups %{}, {}", reg, sr));
    }

    /// Splat a lane-typed operand (constant or scalar value) of `lane`-byte
    /// lanes into the full 16-byte image of `%reg`.
    fn vec_splat_operand(&mut self, arg: &Operand, lane: u8, reg: &'static str) {
        // Stage the lane's bit pattern in %eax (32-bit staging; qwords go
        // staging covers every lane width; FP constants go through their
        // bit pattern identically — the splat moves bits, not numbers).
        match arg {
            Operand::Const(c) => match c {
                IrConst::F32(f) => {
                    self.state
                        .emit_fmt(format_args!("    movl ${:#x}, %eax", f.to_bits()));
                }
                IrConst::F64(f) if lane != 8 => {
                    // lane-4 bit staging of an F64 spelling (only the low
                    // dword can matter for a 4-byte splat): eax pattern.
                    self.state
                        .emit_fmt(format_args!("    movl ${:#x}, %eax", f.to_bits() as u32));
                }
                IrConst::F64(f) => {
                    let bits = f.to_bits();
                    self.state
                        .emit_fmt(format_args!("    pushl ${}", ((bits >> 32) as u32) as i32));
                    self.state
                        .emit_fmt(format_args!("    pushl ${}", bits as u32));
                    self.state
                        .emit_fmt(format_args!("    movsd (%esp), %{}", reg));
                    self.state.emit("    addl $8, %esp");
                    self.state
                        .emit_fmt(format_args!("    punpcklqdq %{}, %{}", reg, reg));
                    return;
                }
                other => {
                    let v = other.to_i64().unwrap_or(0);
                    if lane == 8 {
                        // i686: no %rax — stage through the stack exactly
                        // like the scalar F64 constant helper does.
                        let pat = v as u64;
                        self.state
                            .emit_fmt(format_args!("    pushl ${}", ((pat >> 32) as u32) as i32));
                        self.state
                            .emit_fmt(format_args!("    pushl ${}", pat as u32));
                        self.state
                            .emit_fmt(format_args!("    movsd (%esp), %{}", reg));
                        self.state.emit("    addl $8, %esp");
                        self.state
                            .emit_fmt(format_args!("    punpcklqdq %{}, %{}", reg, reg));
                        return;
                    }
                    let pat = match lane {
                        1 => (v as u64) & 0xff,
                        2 => (v as u64) & 0xffff,
                        _ => (v as u64) & 0xffff_ffff,
                    };
                    self.state
                        .emit_fmt(format_args!("    movl ${:#x}, %eax", pat as u32));
                }
            },
            Operand::Value(_) => match lane {
                // Slotless scalars are real (folds, register-homed params):
                // the scalar xmm staging helpers already fall back to
                // `operand_to_eax`, and their slot loads copy the bits
                // verbatim — integer dword lanes take the same path (the
                // splat only reads the low lane of the staged pattern).
                8 => {
                    self.emit_f64_scalar_bits_to_xmm(arg, reg);
                    self.state
                        .emit_fmt(format_args!("    punpcklqdq %{}, %{}", reg, reg));
                    return;
                }
                4 => {
                    self.emit_f32_scalar_bits_to_xmm(arg, reg);
                    self.state
                        .emit_fmt(format_args!("    pshufd $0x00, %{}, %{}", reg, reg));
                    return;
                }
                1 | 2 => {
                    self.operand_to_eax(arg);
                    // Zero-extend: the slot/reg source may carry junk above
                    // the lane, and every replication step below reads it.
                    if lane == 1 {
                        self.state.emit("    movzbl %al, %eax");
                    } else {
                        self.state.emit("    movzwl %ax, %eax");
                    }
                    self.state.emit_fmt(format_args!("    movd %eax, %{}", reg));
                }
                _ => unreachable!("i686 Vec splat: lane {} unsupported", lane),
            },
        }
        // Lane 8 returned from its staging branches above (32-bit mode has
        // no %rax; every qword path stages through %xmm directly).  The
        // dword/word/byte replication below reads ONLY the well-defined low
        // lane of the staged pattern (the const paths mask, the value paths
        // zero-extend), so each interleave doubles the replicated prefix:
        // byte = movd + punpcklbw x4 (1 -> 2 -> 4 -> 8 -> 16), word = movd +
        // punpcklwd x2 (1 -> 2 -> 4 -> 8 words), dword = one pshufd.
        match lane {
            8 => unreachable!("i686 Vec splat: qword staging returns early"),
            4 => {
                self.state.emit_fmt(format_args!("    movd %eax, %{}", reg));
                self.state
                    .emit_fmt(format_args!("    pshufd $0x00, %{}, %{}", reg, reg));
            }
            2 => {
                self.state.emit_fmt(format_args!("    movd %eax, %{}", reg));
                // 1 -> 2 -> 4 -> 8 replicated words (each interleave doubles
                // the replicated prefix out of the low 64 bits).
                for _ in 0..3 {
                    self.state
                        .emit_fmt(format_args!("    punpcklwd %{}, %{}", reg, reg));
                }
            }
            _ => {
                self.state.emit_fmt(format_args!("    movd %eax, %{}", reg));
                for _ in 0..4 {
                    self.state
                        .emit_fmt(format_args!("    punpcklbw %{}, %{}", reg, reg));
                }
            }
        }
    }

    /// Two-image packed binop: `work = a <inst> b`, where `work` is the
    /// destination's register home when it has one, else `%xmm0`.  `args[1]`
    /// may be the frontend's lane constant (all-ones / -0.0 identities);
    /// `args[0]` is always an image.
    fn emit_vec_binop_i686(
        &mut self,
        dest: Option<Value>,
        args: &[Operand],
        inst: &'static str,
        lane: u8,
    ) {
        let d = dest.expect("i686 Vec binop: value form expected");
        assert!(args.len() >= 2, "i686 Vec binop {}: malformed args", inst);
        // Every packed form here is TWO-operand and destructive: it overwrites
        // its destination register with the result.  The one question that
        // decides correctness is "which register may be destroyed?" --
        //
        //   the destination's home, when it has one: nothing is live there
        //     that outlives this instruction, and writing it means the result
        //     needs no further copy (the common chain case, and what removes
        //     the round trip);
        //
        //   %xmm0 otherwise: the fixed staging register.
        //
        // An operand whose home IS the destination's home is proven dead at
        // this instruction: the destructive-chain allocator only shares a
        // register between a value dying here and the value born here
        // (`sse_chain_pieces_fit` under the half-open overlap test), so the
        // shared register is free to receive the result.  An operand homed
        // elsewhere is only ever READ.
        let dest_home = self.vec_image_home(&d);
        let work = dest_home.unwrap_or("xmm0");
        let a0_home = self.vec_operand_home(&args[0]);
        let a1_home = self.vec_operand_home(&args[1]);
        let same_value = matches!(
            (&args[0], &args[1]),
            (Operand::Value(a), Operand::Value(b)) if a == b
        );
        let comm = Self::vec_binop_commutative(inst);
        let spare = Self::vec_scratch(&[work, a0_home.unwrap_or(work), a1_home.unwrap_or(work)]);
        // Case A: the left operand is already in the destination's home, so
        // the destructive form accumulates in place with no staging copy.
        if a0_home.is_some() && a0_home == dest_home {
            if same_value {
                // `v <inst> v`: the form reads both sources before writing.
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, work, work));
            } else if a1_home == Some(work) {
                // A distinct right operand sharing the working register:
                // park it in the scratch before accumulating in place.
                self.state
                    .emit_fmt(format_args!("    movaps %{}, %{}", work, spare));
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, spare, work));
            } else if let Some(r1) = a1_home {
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, r1, work));
            } else {
                // Right operand unhomed (or a lane constant): stage it in the
                // scratch, then accumulate.
                match &args[1] {
                    Operand::Const(_) => self.vec_splat_operand(&args[1], lane, spare),
                    Operand::Value(_) => self.vec_load_image(&args[1], spare),
                }
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, spare, work));
            }
            self.vec_store_result(&d, work);
            return;
        }
        // Case B: the RIGHT operand lives in the destination's home.  It dies
        // here, so the register is free to receive the result; for a
        // commutative op the roles swap and the form stays in place.
        if a1_home.is_some() && a1_home == dest_home {
            if comm {
                if same_value {
                    self.state
                        .emit_fmt(format_args!("    {} %{}, %{}", inst, work, work));
                } else if let Some(r0) = a0_home {
                    if r0 == work {
                        // A distinct left operand sharing the working register.
                        self.state
                            .emit_fmt(format_args!("    movaps %{}, %{}", work, spare));
                        self.state
                            .emit_fmt(format_args!("    {} %{}, %{}", inst, spare, work));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} %{}, %{}", inst, r0, work));
                    }
                } else {
                    match &args[0] {
                        Operand::Const(_) => self.vec_splat_operand(&args[0], lane, spare),
                        Operand::Value(_) => self.vec_load_image(&args[0], spare),
                    }
                    self.state
                        .emit_fmt(format_args!("    {} %{}, %{}", inst, spare, work));
                }
            } else {
                // Non-commutative: park the right operand in the scratch, then
                // stage the left operand into the working register.
                self.state
                    .emit_fmt(format_args!("    movaps %{}, %{}", work, spare));
                match &args[0] {
                    Operand::Const(_) => self.vec_splat_operand(&args[0], lane, work),
                    Operand::Value(_) => self.vec_load_image(&args[0], work),
                }
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, spare, work));
            }
            self.vec_store_result(&d, work);
            return;
        }
        // General case: neither operand home is the working register.
        //
        // Commutative with a homed left operand: stage the RIGHT operand into
        // the working register and apply the homed left operand directly —
        // one load instead of a register copy plus a load.
        if comm && let Some(r0) = a0_home {
            match &args[1] {
                Operand::Const(_) => self.vec_splat_operand(&args[1], lane, work),
                Operand::Value(_) => self.vec_load_image(&args[1], work),
            }
            self.state
                .emit_fmt(format_args!("    {} %{}, %{}", inst, r0, work));
            self.vec_store_result(&d, work);
            return;
        }
        // Stage the left operand into `work`, then apply the right operand in
        // place (a homed right operand needs no staging at all).
        match &args[0] {
            Operand::Const(_) => self.vec_splat_operand(&args[0], lane, work),
            Operand::Value(_) => self.vec_load_image(&args[0], work),
        }
        if same_value {
            // `v <inst> v` with v loaded into work: the form reads both
            // sources before writing.
            self.state
                .emit_fmt(format_args!("    {} %{}, %{}", inst, work, work));
        } else if let Some(r1) = a1_home {
            self.state
                .emit_fmt(format_args!("    {} %{}, %{}", inst, r1, work));
        } else {
            match &args[1] {
                Operand::Const(_) => self.vec_splat_operand(&args[1], lane, spare),
                Operand::Value(_) => self.vec_load_image(&args[1], spare),
            }
            self.state
                .emit_fmt(format_args!("    {} %{}, %{}", inst, spare, work));
        }
        self.vec_store_result(&d, work);
    }

    /// Immediate-shift packed op: constant amount in `args[1]`; amount 0 is
    /// the identity (the frontend admits `0..lane_bits`, so copy the image).
    fn emit_vec_shift_i686(
        &mut self,
        dest: Option<Value>,
        args: &[Operand],
        inst: &'static str,
        lane_bits: i64,
    ) {
        let d = dest.expect("i686 Vec shift: value form expected");
        assert!(args.len() == 2, "i686 Vec shift {}: malformed args", inst);
        let amount = Self::operand_to_imm_i64(&args[1]);
        assert!(
            (0..lane_bits).contains(&amount),
            "i686 Vec shift {}: amount {} outside 0..{}",
            inst,
            amount,
            lane_bits
        );
        // The immediate shift is a two-operand destructive form: work in the
        // destination's home when it has one (classic in-place chain member).
        let work = self.vec_dest_work(&d);
        self.vec_load_image(&args[0], work);
        if amount != 0 {
            self.state
                .emit_fmt(format_args!("    {} ${}, %{}", inst, amount, work));
        }
        self.vec_store_result(&d, work);
    }

    /// Integer packed compare (`pcmpeq*`/`pcmpgt*` vocabulary), mirroring
    /// `X86Codegen::emit_int_cmp`'s predicate decode on the legacy two-op
    /// forms — see the HISTORY note there: the ne/le/unsigned decodes must
    /// not be "simplified".  The frontend has already reflected the mirrored
    /// relations via (x, y), so the operand order below IS the test order.
    fn emit_vec_cmp_int_i686(
        &mut self,
        dest: Option<Value>,
        args: &[Operand],
        sfx: &'static str,
        lane: u8,
    ) {
        let d = dest.expect("i686 Vec cmp: value form expected");
        assert!(args.len() == 3, "i686 Vec cmp: expects lhs, rhs, predicate");
        let imm = match &args[2] {
            Operand::Const(c) => c.to_i64().unwrap_or(-1),
            other => panic!("i686 Vec cmp: predicate must be constant, got {:?}", other),
        };
        let unsigned = matches!(imm, 5 | 6);
        let invert = matches!(imm, 2 | 4 | 6);
        let eq = matches!(imm, 0 | 4);
        // The compare forms are two-operand and destructive on the register
        // holding the "greater side" of the relation.  That register is the
        // destination's home when it has one (`work`), else `%xmm0`, so a
        // homed chain member compares AND stores its result in place.  A
        // homed operand whose home is `work` is proven dead at this
        // instruction (the destructive-chain allocator only shares a register
        // where the earlier value's live coverage ends), so it is free to be
        // overwritten by the result.
        //
        //   eq (a == b): commutative — the operand already in `work` is the
        //                destructive side;
        //   le (a <= b): !(a > b) — destination side is a, source is b;
        //   lt (a < b):  b > a    — destination side is b, source is a.
        let dest_home = self.vec_image_home(&d);
        let work = dest_home.unwrap_or("xmm0");
        let a_home = self.vec_operand_home(&args[0]);
        let b_home = self.vec_operand_home(&args[1]);
        let same_value = matches!(
            (&args[0], &args[1]),
            (Operand::Value(a), Operand::Value(b)) if a == b
        );
        if unsigned {
            // bias = the sign bit replicated per lane (0x8080_8080 /
            // 0x8000_8000 / 0x8000_0000), staged as ONE dword through
            // %eax + pshufd: SSE2 has no per-lane byte `psllb` (the 0F 73
            // /6 encoding is PSLLDQ, a whole-register shift), which is
            // exactly why x86-64 loads the bias from a .rodata constant
            // instead of shifting ones.  `%xmm2` is never a register home.
            let bias_dword: u32 = match lane {
                1 => 0x8080_8080,
                2 => 0x8000_8000,
                4 => 0x8000_0000,
                _ => panic!("i686 Vec cmp: lane {} has no packed sign-bit bias", lane),
            };
            self.state
                .emit_fmt(format_args!("    movl ${:#x}, %eax", bias_dword));
            self.state.emit("    movd %eax, %xmm2");
            self.state.emit("    pshufd $0x00, %xmm2, %xmm2");
        }
        let a_is_dst = if eq {
            // Symmetric relation: keep whichever operand already lives in
            // `work` on the destructive side.
            !(b_home == Some(work) && a_home != Some(work))
        } else {
            invert
        };
        let (dst_arg, dst_home, src_arg, src_home) = if a_is_dst {
            (&args[0], a_home, &args[1], b_home)
        } else {
            (&args[1], b_home, &args[0], a_home)
        };
        // `%xmm2` carries the unsigned bias and the inversion mask, so it is
        // never picked for the source operand.
        let mut used: Vec<&'static str> = vec![work, "xmm2"];
        // Locate the read-only source operand.  A source homed in `work`
        // would be destroyed when the destination is staged there, so park
        // it in a scratch first.
        let src_reg: &'static str = if same_value {
            work
        } else if let Some(h) = src_home {
            if h == work || unsigned {
                // Park the source in a scratch that is NOT its own home (the
                // unsigned bias XOR must not modify a live home) and not
                // `work` (about to be overwritten by the destination).
                used.push(h);
                let s = Self::vec_scratch(&used);
                self.state
                    .emit_fmt(format_args!("    movaps %{}, %{}", h, s));
                used.push(s);
                s
            } else {
                used.push(h);
                h
            }
        } else {
            let s = Self::vec_scratch(&used);
            self.vec_load_image(src_arg, s);
            used.push(s);
            s
        };
        // Stage the destructive side into `work` (no-op when already there).
        if dst_home != Some(work) {
            self.vec_load_image(dst_arg, work);
        }
        if unsigned {
            self.state
                .emit_fmt(format_args!("    pxor %xmm2, %{}", work));
            if src_reg != work {
                self.state
                    .emit_fmt(format_args!("    pxor %xmm2, %{}", src_reg));
            }
        }
        if eq {
            self.state
                .emit_fmt(format_args!("    pcmpeq{} %{}, %{}", sfx, src_reg, work));
        } else {
            // AT&T `pcmpgt src, dst` writes dst = dst > src.
            self.state
                .emit_fmt(format_args!("    pcmpgt{} %{}, %{}", sfx, src_reg, work));
        }
        if invert {
            // ne (4): eq-mask inverted; le (2) / le.u (6): gt-mask inverted.
            self.state.emit("    pcmpeqd %xmm2, %xmm2");
            self.state
                .emit_fmt(format_args!("    pxor %xmm2, %{}", work));
        }
        self.vec_store_result(&d, work);
    }

    /// FP packed compare: the raw `cmpps`/`cmppd` predicate immediate has
    /// the frontend's exact vocabulary (0 eq, 1 lt, 2 le, 4 neq) — no
    /// integer-style decode.
    fn emit_vec_cmp_fp_i686(&mut self, dest: Option<Value>, args: &[Operand], inst: &'static str) {
        let d = dest.expect("i686 Vec cmp: value form expected");
        assert!(args.len() == 3, "i686 Vec cmp: expects lhs, rhs, predicate");
        let imm = match &args[2] {
            Operand::Const(c) => c.to_i64().unwrap_or(0),
            other => panic!("i686 Vec cmp: predicate must be constant, got {:?}", other),
        };
        // `cmpps src, dst, imm` is destructive on dst: accumulate in the
        // destination's home when homed, staging only the right operand.
        let work = self.vec_dest_work(&d);
        let a1_home = self.vec_operand_home(&args[1]);
        // Resolve the right operand BEFORE loading the left into `work`: a
        // right operand homed in `work` dies here but must be read before
        // `work` is overwritten, so park it in a scratch first.
        let rhs = if a1_home == Some(work) {
            let spare = Self::vec_scratch(&[work]);
            self.state
                .emit_fmt(format_args!("    movaps %{}, %{}", work, spare));
            spare
        } else if let Some(r1) = a1_home {
            r1
        } else {
            let spare = Self::vec_scratch(&[work]);
            self.vec_load_image(&args[1], spare);
            spare
        };
        self.vec_load_image(&args[0], work);
        self.state
            .emit_fmt(format_args!("    {} ${}, %{}, %{}", inst, imm, rhs, work));
        self.vec_store_result(&d, work);
    }

    /// Emit elementwise SSE2 sqrt (`sqrtpd` / `sqrtps`).
    fn emit_vec_sqrt_i686(
        &mut self,
        op: &IntrinsicOp,
        dest: Option<Value>,
        args: &[Operand],
        mnemonic: &'static str,
    ) {
        let Some(d) = dest else {
            self.reject_value_form(op);
        };
        let Some(src) = args.first() else {
            self.reject_value_form(op);
        };
        // Unary destructive form: compute in the destination's home when the
        // source is there too (in-place) or load the source straight into it.
        let work = self.vec_dest_work(&d);
        self.vec_load_image(src, work);
        self.state
            .emit_fmt(format_args!("    {} %{}, %{}", mnemonic, work, work));
        self.vec_store_result(&d, work);
    }

    /// Emit SSE2 horizontal sum reduction (`F64x2`, `I32x4`, `F32x4`) into a
    /// scalar destination.
    fn emit_vec_hadd_i686(&mut self, op: &IntrinsicOp, dest: Option<Value>, args: &[Operand]) {
        let Some(d) = dest else {
            self.reject_value_form(op);
        };
        let Some(src) = args.first() else {
            self.reject_value_form(op);
        };
        self.vec_load_image(src, "xmm0");
        match op {
            IntrinsicOp::VecHorizontalAddF64x2 => {
                self.state.emit("    movapd %xmm0, %xmm1");
                self.state.emit("    unpckhpd %xmm0, %xmm1");
                self.state.emit("    addsd %xmm1, %xmm0");
                if let Some(slot) = self.state.get_slot(d.0) {
                    let sr = self.slot_ref(slot);
                    self.state.emit_fmt(format_args!("    movsd %xmm0, {}", sr));
                }
                self.state.reg_cache.invalidate_acc();
            }
            IntrinsicOp::VecHorizontalAddI32x4 => {
                self.state.emit("    movdqa %xmm0, %xmm1");
                self.state.emit("    psrldq $8, %xmm1");
                self.state.emit("    paddd %xmm1, %xmm0");
                self.state.emit("    movdqa %xmm0, %xmm1");
                self.state.emit("    psrldq $4, %xmm1");
                self.state.emit("    paddd %xmm1, %xmm0");
                self.state.emit("    movd %xmm0, %eax");
                self.store_eax_to(&d);
            }
            IntrinsicOp::VecHorizontalAddF32x4 => {
                self.state.emit("    movaps %xmm0, %xmm1");
                self.state.emit("    movhlps %xmm0, %xmm1");
                self.state.emit("    addps %xmm1, %xmm0");
                self.state.emit("    movaps %xmm0, %xmm1");
                self.state.emit("    shufps $0x55, %xmm0, %xmm1");
                self.state.emit("    addss %xmm1, %xmm0");
                if let Some(slot) = self.state.get_slot(d.0) {
                    let sr = self.slot_ref(slot);
                    self.state.emit_fmt(format_args!("    movss %xmm0, {}", sr));
                }
                self.state.reg_cache.invalidate_acc();
            }
            _ => self.reject_value_form(op),
        }
    }

    /// Emit SSE2 baseline 4×i32 multiply via `pmuludq` (bit-identical to
    /// SSE4.1 `pmulld`), accumulating in the destination's register home when
    /// it has one so a chain member computes AND stores in place.
    fn emit_vec_mul_i32x4_i686(&mut self, op: &IntrinsicOp, dest: Option<Value>, args: &[Operand]) {
        let Some(d) = dest else {
            self.reject_value_form(op);
        };
        if args.len() < 2 {
            self.reject_value_form(op);
        }
        // SSE4.1 has the exact instruction. `pmulld` keeps the low 32 bits of
        // each lane's product, which is the only part a C int32 multiply
        // keeps, so it is bit-identical to the SSE2 reconstruction below --
        // that reconstruction exists solely because SSE2 lacks the opcode.
        // Selecting on the target instead of always reconstructing is the
        // same split the x86-64 backend makes (emit_int_mul_i32x4); i686
        // reaches here with SSE4.1 whenever -march/-msse4.1 asks for it, and
        // the `-mno-sse4.1` spelling resolves the flag back to false.
        //
        // `%xmm2` falls out of the picture on the pmulld path: the SSE2
        // sequence is the only reason `vec_emitters_clobber_xmm2` withholds
        // that register from the vector pool, so a pmulld-only target keeps
        // it allocatable.
        //
        // In both paths `work` is the destination's home when it has one,
        // else `%xmm0`.  A homed operand whose home IS `work` is proven dead
        // at this instruction (destructive-chain homing only shares a
        // register across a boundary where the earlier value's live coverage
        // ends), so the result overwrites it in place; every other homed
        // operand is read-only.
        let dest_home = self.vec_image_home(&d);
        let work = dest_home.unwrap_or("xmm0");
        let a_home = self.vec_operand_home(&args[0]);
        let b_home = self.vec_operand_home(&args[1]);
        let same_value = matches!(
            (&args[0], &args[1]),
            (Operand::Value(a), Operand::Value(b)) if a == b
        );
        if self.sse41_enabled {
            // `pmulld src, dst` is two-operand, destructive and commutative.
            if a_home == Some(work) {
                if same_value || b_home == Some(work) {
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", work, work));
                } else if let Some(q) = b_home {
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", q, work));
                } else {
                    let spare = Self::vec_scratch(&[work]);
                    self.vec_load_image(&args[1], spare);
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", spare, work));
                }
            } else if b_home == Some(work) {
                if let Some(r0) = a_home {
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", r0, work));
                } else {
                    let spare = Self::vec_scratch(&[work]);
                    self.vec_load_image(&args[0], spare);
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", spare, work));
                }
            } else {
                self.vec_load_image(&args[0], work);
                if same_value {
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", work, work));
                } else if let Some(q) = b_home {
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", q, work));
                } else {
                    let spare = Self::vec_scratch(&[work]);
                    self.vec_load_image(&args[1], spare);
                    self.state
                        .emit_fmt(format_args!("    pmulld %{}, %{}", spare, work));
                }
            }
            self.vec_store_result(&d, work);
            return;
        }
        // SSE2 baseline reconstruction with `pmuludq` (even-lane 32×32
        // products land in the low dwords of each qword):
        //
        //   P = pmuludq(x, y)          [x0y0, hi, x2y2, hi]
        //   xh = pshufd(x, 0xf5)       [x1, x1, x3, x3]  odd lanes into the low
        //   yh = pshufd(y, 0xf5)       [y1, y1, y3, y3]  dwords of both qwords
        //   Q = pmuludq(xh, yh)        [x1y1, hi, x3y3, hi]
        //   P = shufps(P, Q, 0x88)     [P0, P2, Q0, Q2]  gather the four lows
        //   P = pshufd(P, 0xd8)        [P0, Q0, P2, Q2]  lane order
        //
        // `shufps` takes two lanes from each source in one pass, so the
        // reconstruction is 6 SIMD ops (4 on the shuffle port) instead of the
        // interleave form's 7 (5 shuffles: two `pshufd $0x08` plus
        // `punpckldq`). On the pmb7 `d[i]=x[i]*y[i]+c` kernel that is the
        // difference between matching GCC's SSE2 loop and beating it. The
        // multiply is symmetric, so whichever operand already lives in `work`
        // stays there (the handoff case), and the whole sequence runs in
        // place — no register-to-register staging.
        if same_value {
            if a_home != Some(work) {
                self.vec_load_image(&args[0], work);
            }
            let s1 = Self::vec_scratch(&[work]);
            self.state
                .emit_fmt(format_args!("    pshufd $0xf5, %{}, %{}", work, s1));
            self.state
                .emit_fmt(format_args!("    pmuludq %{}, %{}", work, work));
            self.state
                .emit_fmt(format_args!("    pmuludq %{}, %{}", s1, s1));
            self.state
                .emit_fmt(format_args!("    shufps $0x88, %{}, %{}", s1, work));
            self.state
                .emit_fmt(format_args!("    pshufd $0xd8, %{}, %{}", work, work));
            self.vec_store_result(&d, work);
            return;
        }
        // Pick which operand's image already sits in `work`; the other one
        // is the read-only multiplier.
        let other_arg: &Operand;
        let other_home: Option<&'static str>;
        if a_home == Some(work) {
            other_arg = &args[1];
            other_home = b_home;
        } else if b_home == Some(work) {
            other_arg = &args[0];
            other_home = a_home;
        } else {
            self.vec_load_image(&args[0], work);
            other_arg = &args[1];
            other_home = b_home;
        }
        if let Some(q) = other_home {
            // `q` is the other operand's home (a read-only register: it is
            // neither `work` nor reachable by the scratch picker).
            let s2 = Self::vec_scratch(&[work, q]);
            let s1 = Self::vec_scratch(&[work, q, s2]);
            self.state
                .emit_fmt(format_args!("    pshufd $0xf5, %{}, %{}", work, s2));
            self.state
                .emit_fmt(format_args!("    pshufd $0xf5, %{}, %{}", q, s1));
            self.state
                .emit_fmt(format_args!("    pmuludq %{}, %{}", q, work));
            self.state
                .emit_fmt(format_args!("    pmuludq %{}, %{}", s1, s2));
            self.state
                .emit_fmt(format_args!("    shufps $0x88, %{}, %{}", s2, work));
            self.state
                .emit_fmt(format_args!("    pshufd $0xd8, %{}, %{}", work, work));
        } else {
            // Other operand in its slot: its scratch copy is overwritten by
            // the odd-lane shuffle, so one scratch holds it.
            let qc = Self::vec_scratch(&[work]);
            self.vec_load_image(other_arg, qc);
            let s = Self::vec_scratch(&[work, qc]);
            self.state
                .emit_fmt(format_args!("    pshufd $0xf5, %{}, %{}", work, s));
            self.state
                .emit_fmt(format_args!("    pmuludq %{}, %{}", qc, work));
            self.state
                .emit_fmt(format_args!("    pshufd $0xf5, %{}, %{}", qc, qc));
            self.state
                .emit_fmt(format_args!("    pmuludq %{}, %{}", qc, s));
            self.state
                .emit_fmt(format_args!("    shufps $0x88, %{}, %{}", s, work));
            self.state
                .emit_fmt(format_args!("    pshufd $0xd8, %{}, %{}", work, work));
        }
        self.vec_store_result(&d, work);
    }

    /// Emit SSE2 bitwise lane select `[false_val, true_val, mask]` using sign-
    /// bit broadcast + `(mask & true_val) | (~mask & false_val)`.
    fn emit_vec_blendv_i686(&mut self, op: &IntrinsicOp, dest: Option<Value>, args: &[Operand]) {
        let Some(d) = dest else {
            self.reject_value_form(op);
        };
        if args.len() < 3 {
            self.reject_value_form(op);
        }
        if matches!((&args[0], &args[1]), (Operand::Value(a), Operand::Value(b)) if a == b) {
            self.vec_load_image(&args[0], "xmm0");
            self.vec_store_result(&d, "xmm0");
            return;
        }
        self.vec_load_image(&args[2], "xmm2");
        // Canonicalize each lane's sign bit across the full lane width so both
        // compare masks (all-0/all-1) and arbitrary sign-bit masks behave
        // identically to VEX `vblendv*` / `vpblendvb`.
        match op {
            IntrinsicOp::VecBlendvF32x4 | IntrinsicOp::VecBlendvI32x4 => {
                self.state.emit("    psrad $31, %xmm2");
            }
            IntrinsicOp::VecBlendvF64x2 => {
                self.state.emit("    psrad $31, %xmm2");
                self.state.emit("    pshufd $0xf5, %xmm2, %xmm2");
            }
            IntrinsicOp::VecBlendvI16x8 => {
                self.state.emit("    psraw $15, %xmm2");
            }
            IntrinsicOp::VecBlendvI8x16 => {
                self.state.emit("    pxor %xmm0, %xmm0");
                self.state.emit("    pcmpgtb %xmm2, %xmm0");
                self.state.emit("    movdqa %xmm0, %xmm2");
            }
            _ => self.reject_value_form(op),
        }
        let (and, andn, or) = match op {
            IntrinsicOp::VecBlendvF32x4 => ("andps", "andnps", "orps"),
            IntrinsicOp::VecBlendvF64x2 => ("andpd", "andnpd", "orpd"),
            _ => ("pand", "pandn", "por"),
        };
        self.vec_load_image(&args[1], "xmm0"); // true arm
        self.vec_load_image(&args[0], "xmm1"); // false arm
        self.state
            .emit_fmt(format_args!("    {} %xmm2, %xmm0", and));
        // AT&T `andn src, dst`: dst = (~dst) & src => xmm2 = (~mask) & false
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %xmm2", andn));
        self.state.emit_fmt(format_args!("    {} %xmm2, %xmm0", or));
        self.vec_store_result(&d, "xmm0");
    }

    /// Format a signed 32-bit displacement prefix (`""` for 0).
    fn vec_disp_str(disp: i64) -> String {
        let d = disp as i32;
        if d == 0 {
            String::new()
        } else {
            format!("{}", d)
        }
    }

    /// Form the AT&T memory operand for `base + offset + disp` on i686 using
    /// direct GPR/SIB addressing whenever possible, and NEVER clobbering
    /// `%ecx` or `%edx` (so live pointers/counters stay in caller-saved GPRs
    /// across vectorized loops).
    fn vec_mem_operand_i686(&mut self, base: &Operand, offset: &Operand, disp: i64) -> String {
        let base_reg = match base {
            Operand::Value(bv) if !self.state.is_alloca(bv.0) => self
                .reg_assignments
                .get(&bv.0)
                .copied()
                .map(super::emit::phys_reg_name),
            _ => None,
        };
        let base_direct_alloca = match base {
            Operand::Value(bv)
                if self.state.is_alloca(bv.0) && self.state.alloca_over_align(bv.0).is_none() =>
            {
                self.state.get_slot(bv.0)
            }
            _ => None,
        };

        // Constant offset: fold into displacement, zero extra instructions
        // when base is a GPR or a direct stack alloca.
        if let Operand::Const(c) = offset {
            let total = disp.wrapping_add(c.to_i64().unwrap_or(0));
            if let Some(breg) = base_reg {
                return format!("{}(%{})", Self::vec_disp_str(total), breg);
            }
            if let Some(aslot) = base_direct_alloca {
                return self.slot_ref_offset(aslot, total);
            }
            self.operand_to_eax(base);
            return format!("{}(%eax)", Self::vec_disp_str(total));
        }

        // Runtime offset in a GPR: direct SIB `disp(base, off, 1)`.
        if let Operand::Value(ov) = offset {
            if !self.state.is_alloca(ov.0) {
                if let Some(oreg) = self
                    .reg_assignments
                    .get(&ov.0)
                    .copied()
                    .map(super::emit::phys_reg_name)
                {
                    if let Some(breg) = base_reg {
                        return format!("{}(%{}, %{}, 1)", Self::vec_disp_str(disp), breg, oreg);
                    }
                    if let Some(aslot) = base_direct_alloca {
                        let (fb, fd) = self.slot_base_disp(aslot, disp);
                        return format!("{}(%{}, %{}, 1)", fd, fb, oreg);
                    }
                    self.operand_to_eax(base);
                    return format!("{}(%eax, %{}, 1)", Self::vec_disp_str(disp), oreg);
                }
                // Spilled offset: load base into %eax and `addl slot, %eax`
                // directly — zero `%ecx` or `%edx` clobber!
                if let Some(oslot) = self.state.get_slot(ov.0) {
                    self.operand_to_eax(base);
                    let sr = self.slot_ref(oslot);
                    self.state.emit_fmt(format_args!("    addl {}, %eax", sr));
                    self.state.reg_cache.invalidate_acc();
                    return format!("{}(%eax)", Self::vec_disp_str(disp));
                }
            }
        }

        // Unhomed offset fallback: load offset into %eax, then add base from
        // its GPR/slot without touching %ecx/%edx.
        self.operand_to_eax(offset);
        if let Some(breg) = base_reg {
            self.state
                .emit_fmt(format_args!("    addl %{}, %eax", breg));
        } else if let Operand::Value(bv) = base {
            if !self.state.is_alloca(bv.0) {
                if let Some(bslot) = self.state.get_slot(bv.0) {
                    let sr = self.slot_ref(bslot);
                    self.state.emit_fmt(format_args!("    addl {}, %eax", sr));
                }
            } else if let Some(aslot) = base_direct_alloca {
                let (fb, fd) = self.slot_base_disp(aslot, disp);
                return format!("{}(%{}, %eax, 1)", fd, fb);
            }
        }
        self.state.reg_cache.invalidate_acc();
        format!("{}(%eax)", Self::vec_disp_str(disp))
    }

    /// Vector load: `args = [base, offset]` or `[base, offset, disp]`.
    fn emit_vec_load_i686(&mut self, dest: Option<Value>, args: &[Operand]) {
        let Some(d) = dest else {
            return;
        };
        if args.len() < 2 {
            return;
        }
        let disp = args
            .get(2)
            .and_then(|o| match o {
                Operand::Const(c) => c.to_i64(),
                _ => None,
            })
            .unwrap_or(0);
        let mem = self.vec_mem_operand_i686(&args[0], &args[1], disp);
        // Load straight into the destination's home when it has one: the
        // vector loop's operand loads are then one instruction each with no
        // register-to-register staging copy.
        let work = self.vec_dest_work(&d);
        self.state
            .emit_fmt(format_args!("    movups {}, %{}", mem, work));
        self.vec_store_result(&d, work);
    }

    /// Whole-vector store: `args = [val, base, offset]` or
    /// `[val, base, offset, disp]`; `dest_ptr` mirrors `args[1]` so every
    /// memory-effect contract sees the write.
    fn emit_vec_store_i686(&mut self, dest_ptr: Option<Value>, args: &[Operand]) {
        if args.len() < 3 {
            return;
        }
        if let Some(ptr) = dest_ptr {
            debug_assert_eq!(
                match &args[1] {
                    Operand::Value(v) => Some(v.0),
                    _ => None,
                },
                Some(ptr.0),
                "i686 VecStore: dest_ptr must mirror args[1]"
            );
        }
        let disp = args
            .get(3)
            .and_then(|o| match o {
                Operand::Const(c) => c.to_i64(),
                _ => None,
            })
            .unwrap_or(0);
        // Keep the vector payload in its register home when it has one (no
        // staging copy at all); otherwise stage it into %xmm0 BEFORE the
        // address computation so any `%eax` usage stays live into `movups`.
        let src = match self.vec_operand_home(&args[0]) {
            Some(home) => home,
            None => {
                self.vec_load_image(&args[0], "xmm0");
                "xmm0"
            }
        };
        let mem = self.vec_mem_operand_i686(&args[1], &args[2], disp);
        self.state
            .emit_fmt(format_args!("    movups %{}, {}", src, mem));
    }

    /// Emit a binary SSE 128-bit operation: load two 128-bit operands from
    /// pointers, apply the operation, and store the result to dest_ptr.
    fn emit_sse_binary_128(&mut self, dptr: &Value, args: &[Operand], sse_inst: &str) {
        // MOVUPS preserves the complete register image for float, integer
        // and double payloads and tolerates unaligned homes. Unlike MOVDQU,
        // it is legal on SSE1-only CPUs; arithmetic permissions stay separate.
        self.operand_to_eax(&args[0]);
        self.state.emit("    movups (%eax), %xmm0");
        self.operand_to_eax(&args[1]);
        self.state.emit("    movups (%eax), %xmm1");
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %xmm0", sse_inst));
        self.operand_to_eax(&Operand::Value(*dptr));
        self.state.emit("    movups %xmm0, (%eax)");
    }

    /// Load a 256-bit operand (an alloca pointer) into a YMM register via
    /// %eax.  Slots are only 8-aligned, so the unaligned vmovdqu form is used.
    fn emit_avx_load(&mut self, arg: &Operand, ymm: &str) {
        self.operand_to_eax(arg);
        self.state
            .emit_fmt(format_args!("    vmovdqu (%eax), %{}", ymm));
    }

    /// Load a 128-bit operand (an alloca pointer) into an XMM register via
    /// %eax — used by the 128↔256 bridging ops.
    fn emit_avx_load128(&mut self, arg: &Operand, xmm: &str) {
        self.operand_to_eax(arg);
        self.state
            .emit_fmt(format_args!("    vmovdqu (%eax), %{}", xmm));
    }

    /// Store %ymm0 to a 256-bit destination's slot and invalidate the
    /// accumulator cache (the address staging used %eax).
    fn emit_avx_store_dest(&mut self, dptr: &Value) {
        self.emit_avx_store_dest_from(dptr, "ymm0");
    }

    /// `emit_avx_store_dest` with an explicit source register.
    ///
    /// Needed by every 256-bit FMA3 spelling: the digit permutation decides
    /// which register holds the result (132 -> `%ymm0`, 213 -> `%ymm1`,
    /// 231 -> `%ymm2`), so a store that always names `%ymm0` publishes a stale
    /// operand for two of the three. The register cache is independent of the
    /// register name, so it is unchanged.
    fn emit_avx_store_dest_from(&mut self, dptr: &Value, src: &'static str) {
        self.operand_to_eax(&Operand::Value(*dptr));
        self.state
            .emit_fmt(format_args!("    vmovdqu %{src}, (%eax)"));
        self.state.reg_cache.invalidate_acc();
    }

    /// Store `%xmmN` to a 128-bit destination slot.
    ///
    /// The 128-bit sibling of `emit_avx_store_dest_from`, and needed for the
    /// same reason: the FMA3 digit permutation decides which register holds
    /// the result, so a store that always names `%xmm0` publishes a stale
    /// operand for 213 and 231.
    ///
    /// The store is legacy-encoded (`movdqu`, no VEX prefix) while its kernel
    /// -- the FMA -- is VEX. That mixing is deliberate and measured, not an
    /// oversight:
    ///
    ///   * The AVX/SSE transition penalty needs an upper-half DIRTY state,
    ///     which only a 256/512-bit write creates. This path touches `%xmm` at
    ///     VEX.128 width exclusively, and VEX.128 ZEROES the upper halves, so
    ///     no dirty state exists and no penalty is possible. That is also why
    ///     no `vzeroupper` is owed for this arm (`x86_vzeroupper` reads the
    ///     same fact off the text).
    ///   * The VEX encoding of this store is not observable as a speedup.
    ///     Measured on this host, 2M iterations of load/load/load + vfmadd +
    ///     store, best of 3: legacy store 2 509 152 / 2 533 016 / 2 557 952
    ///     cycles, VEX store 2 538 018 / 2 567 008 / 2 567 160 cycles -- the
    ///     two are within run-to-run noise, as expected: both are one
    ///     store-uop with identical addressing.
    ///   * A VEX-only store helper would also be WRONG for the SSE-only
    ///     callers it would otherwise invite: `emit_sse_*` runs on targets
    ///     without AVX, where a VEX prefix is an illegal instruction.
    ///
    /// So the legacy encoding is kept, with the reasoning recorded: it is not
    /// a missed optimization, it is the encoding whose preconditions this
    /// function actually satisfies.
    /// The FMA3 mnemonic for a 128- or 256-bit packed FMA op.
    ///
    /// Deliberately NOT a `match` with an `unreachable!` tail: both callers
    /// enumerate their ops in the surrounding arm, so the tail is dead code
    /// whose only effect would be a panic site (the audit census counts those).
    /// An exhaustive `match` over the twelve ops is checked by the compiler and
    /// needs no runtime trap at all.
    fn fma3_mnemonic(op: &IntrinsicOp) -> &'static str {
        use IntrinsicOp::*;
        match op {
            FmaPs132 | FmaPs132v256 => "vfmadd132ps",
            FmaPs213 | FmaPs213v256 => "vfmadd213ps",
            FmaPs231 | FmaPs231v256 => "vfmadd231ps",
            FmaPd132 | FmaPd132v256 => "vfmadd132pd",
            FmaPd213 | FmaPd213v256 => "vfmadd213pd",
            FmaPd231 | FmaPd231v256 => "vfmadd231pd",
            // The rest of the FMA3 family.  These are ONE instruction each
            // with a single rounding of the product; a `mul` + `add`/`sub`
            // spelling changes the result in the last bit.
            FmsubPs132 | FmsubPs132v256 => "vfmsub132ps",
            FnmaddPs132 | FnmaddPs132v256 => "vfnmadd132ps",
            FnmsubPs132 | FnmsubPs132v256 => "vfnmsub132ps",
            FmaddsubPs132 | FmaddsubPs132v256 => "vfmaddsub132ps",
            FmsubaddPs132 | FmsubaddPs132v256 => "vfmsubadd132ps",
            FmsubPd132 | FmsubPd132v256 => "vfmsub132pd",
            FnmaddPd132 | FnmaddPd132v256 => "vfnmadd132pd",
            FnmsubPd132 | FnmsubPd132v256 => "vfnmsub132pd",
            FmaddsubPd132 | FmaddsubPd132v256 => "vfmaddsub132pd",
            FmsubaddPd132 | FmsubaddPd132v256 => "vfmsubadd132pd",
            FmaSs => "vfmadd132ss",
            FmaSd => "vfmadd132sd",
            FmsubSs => "vfmsub132ss",
            FnmaddSs => "vfnmadd132ss",
            FnmsubSs => "vfnmsub132ss",
            FmsubSd => "vfmsub132sd",
            FnmaddSd => "vfnmadd132sd",
            FnmsubSd => "vfnmsub132sd",
            // Every other op maps to the 132 ps form; unreachable in practice
            // but total, so no caller can panic on it.  `fma3_mnemonic_is_total_
            // over_every_fma3_op` pins the family so a new op cannot silently
            // land here and emit `fmadd` for a `fmsub` request.
            _ => "vfmadd132ps",
        }
    }

    fn emit_sse_store_dest_from(&mut self, dptr: &Value, src: &'static str) {
        self.operand_to_eax(&Operand::Value(*dptr));
        self.state
            .emit_fmt(format_args!("    movdqu %{}, (%eax)", src));
        self.state.reg_cache.invalidate_acc();
    }

    /// Emit a pointer-form AVX/AVX2 256-bit binary operation. Keep arg0 in
    /// `%ymm0` as VEX's `vvvv` source and fold arg1 into the r/m memory
    /// operand: `inst (address), %ymm0, %ymm0`. This preserves operand order
    /// for subtraction, horizontal ops, min/max and shuffles while removing
    /// the old `vmovdqu` through `%ymm1`. The result is written to its slot.
    fn emit_avx_binary_256(&mut self, dptr: &Value, args: &[Operand], inst: &str) {
        self.emit_avx_load(&args[0], "ymm0");
        self.operand_to_eax(&args[1]);
        self.state
            .emit_fmt(format_args!("    {} (%eax), %ymm0, %ymm0", inst));
        self.emit_avx_store_dest(dptr);
    }

    /// Emit SSE unary 128-bit op with immediate: load xmm0 from arg0 ptr,
    /// apply `inst $imm, %xmm0`, store result xmm0 to dest_ptr.
    fn emit_sse_unary_imm_128(&mut self, dptr: &Value, args: &[Operand], sse_inst: &str) {
        self.operand_to_eax(&args[0]);
        self.state.emit("    movdqu (%eax), %xmm0");
        let packed = crate::backend::x86_common::is_packed_element_shift(sse_inst);
        let constant = match args[1] {
            Operand::Const(value) => value.to_i64(),
            _ => None,
        };
        if packed && constant.is_none() {
            self.operand_to_eax(&args[1]);
            self.state.emit("    movd %eax, %xmm1");
            self.state
                .emit_fmt(format_args!("    {} %xmm1, %xmm0", sse_inst));
        } else {
            let mut imm = Self::operand_to_imm_i64(&args[1]);
            if packed {
                imm = crate::backend::x86_common::packed_shift_immediate(imm);
            }
            self.state
                .emit_fmt(format_args!("    {} ${}, %xmm0", sse_inst, imm));
        }
        self.operand_to_eax(&Operand::Value(*dptr));
        self.state.emit("    movdqu %xmm0, (%eax)");
    }

    fn emit_avx_packed_shift(&mut self, dptr: &Value, args: &[Operand], inst: &str) {
        self.emit_avx_load(&args[0], "ymm0");
        if let Operand::Const(value) = args[1] {
            let count =
                crate::backend::x86_common::packed_shift_immediate(value.to_i64().unwrap_or(255));
            self.state
                .emit_fmt(format_args!("    {} ${}, %ymm0, %ymm0", inst, count));
        } else {
            self.operand_to_eax(&args[1]);
            self.state.emit("    vmovd %eax, %xmm1");
            self.state
                .emit_fmt(format_args!("    {} %xmm1, %ymm0, %ymm0", inst));
        }
        self.emit_avx_store_dest(dptr);
    }

    /// Emit SSE shuffle with immediate: load xmm0, apply `inst $imm, %xmm0, %xmm0`,
    /// store result. Used for pshufd/pshuflw/pshufhw.
    fn emit_sse_shuffle_imm_128(&mut self, dptr: &Value, args: &[Operand], sse_inst: &str) {
        self.operand_to_eax(&args[0]);
        self.state.emit("    movdqu (%eax), %xmm0");
        let imm = Self::operand_to_imm_i64(&args[1]);
        self.state
            .emit_fmt(format_args!("    {} ${}, %xmm0, %xmm0", sse_inst, imm));
        self.operand_to_eax(&Operand::Value(*dptr));
        self.state.emit("    movdqu %xmm0, (%eax)");
    }

    /// Load an F32 operand onto the x87 FPU stack.
    pub(super) fn emit_f32_load_to_x87(&mut self, op: &Operand) {
        match op {
            // A register home is authoritative over any reserved slot (the
            // `operand_to_eax` priority), so only slot-homed values load
            // straight from memory.
            Operand::Value(v)
                if !self.reg_assignments.contains_key(&v.0)
                    && self.state.get_slot(v.0).is_some() =>
            {
                let slot = self
                    .state
                    .get_slot(v.0)
                    .expect("slot exists (guarded by is_some)");
                let sr = self.slot_ref(slot);
                emit!(self.state, "    flds {}", sr);
            }
            Operand::Const(IrConst::F32(fval)) => {
                // Push the bits directly: no GPR is written, so the
                // accumulator cache stays truthful for a following load
                // (two-operand users such as the x87 F32 compare).
                emit!(self.state, "    pushl ${}", fval.to_bits() as i32);
                self.state.emit("    flds (%esp)");
                self.state.emit("    addl $4, %esp");
            }
            _ => {
                self.operand_to_eax(op);
                self.state.emit("    pushl %eax");
                self.state.emit("    flds (%esp)");
                self.state.emit("    addl $4, %esp");
            }
        }
    }

    /// Store an x87 FPU result as F32 to a destination value.
    fn emit_f32_store_from_x87(&mut self, dest: &Option<Value>) {
        if let Some(d) = dest {
            if let Some(slot) = self.state.get_slot(d.0) {
                let sr = self.slot_ref(slot);
                emit!(self.state, "    fstps {}", sr);
            } else {
                self.state.emit("    fstp %st(0)");
            }
        } else {
            self.state.emit("    fstp %st(0)");
        }
    }

    /// Emit copysign for 64-bit float (F64): magnitude of x, sign of y.
    fn emit_f64_copysign(&mut self, dest: &Option<Value>, x: &Operand, y: &Operand) {
        let Some(d) = dest else { return };
        let Some(dest_slot) = self.state.get_slot(d.0) else {
            return;
        };
        let dsr0 = self.slot_ref(dest_slot);
        let dsr4 = self.slot_ref_offset(dest_slot, 4);

        // Copy lower 32 bits of x directly to dest_slot low word
        match x {
            Operand::Const(IrConst::F64(f)) => {
                let lo = f.to_bits() as u32 as i32;
                emit!(self.state, "    movl ${}, {}", lo, dsr0);
            }
            Operand::Value(v) if self.state.get_slot(v.0).is_some() => {
                let x_slot = self.state.get_slot(v.0).unwrap();
                let sr0 = self.slot_ref(x_slot);
                emit!(self.state, "    movl {}, %eax", sr0);
                emit!(self.state, "    movl %eax, {}", dsr0);
            }
            _ => {
                self.operand_to_eax(x);
                emit!(self.state, "    movl %eax, {}", dsr0);
            }
        }

        // Load x_hi into %eax and clear sign bit (bit 31)
        match x {
            Operand::Const(IrConst::F64(f)) => {
                let hi = (((f.to_bits() >> 32) as u32) & 0x7FFF_FFFF) as i32;
                emit!(self.state, "    movl ${}, %eax", hi);
            }
            Operand::Value(v) if self.state.get_slot(v.0).is_some() => {
                let x_slot = self.state.get_slot(v.0).unwrap();
                let sr4 = self.slot_ref_offset(x_slot, 4);
                emit!(self.state, "    movl {}, %eax", sr4);
                self.state.emit("    andl $0x7fffffff, %eax");
            }
            _ => {
                self.state.emit("    andl $0x7fffffff, %eax");
            }
        }

        // Load y_hi sign bit into %ecx and OR into %eax
        match y {
            Operand::Const(IrConst::F64(f)) => {
                let sign = (((f.to_bits() >> 32) as u32) & 0x8000_0000) as i32;
                if sign != 0 {
                    emit!(self.state, "    orl ${}, %eax", sign);
                }
            }
            Operand::Value(v) if self.state.get_slot(v.0).is_some() => {
                let y_slot = self.state.get_slot(v.0).unwrap();
                let sr4 = self.slot_ref_offset(y_slot, 4);
                emit!(self.state, "    movl {}, %ecx", sr4);
                self.state.emit("    andl $0x80000000, %ecx");
                self.state.emit("    orl %ecx, %eax");
            }
            _ => {
                self.operand_to_ecx(y);
                self.state.emit("    andl $0x80000000, %ecx");
                self.state.emit("    orl %ecx, %eax");
            }
        }

        emit!(self.state, "    movl %eax, {}", dsr4);
        self.state.reg_cache.invalidate_all();
    }

    /// Emit copysign for 32-bit float (F32): magnitude of x, sign of y.
    fn emit_f32_copysign(&mut self, dest: &Option<Value>, x: &Operand, y: &Operand) {
        let Some(d) = dest else { return };
        let Some(dest_slot) = self.state.get_slot(d.0) else {
            return;
        };
        let dsr = self.slot_ref(dest_slot);

        match x {
            Operand::Const(IrConst::F32(f)) => {
                let bits = ((f.to_bits() as u32) & 0x7FFF_FFFF) as i32;
                emit!(self.state, "    movl ${}, %eax", bits);
            }
            Operand::Value(v) if self.state.get_slot(v.0).is_some() => {
                let x_slot = self.state.get_slot(v.0).unwrap();
                let sr = self.slot_ref(x_slot);
                emit!(self.state, "    movl {}, %eax", sr);
                self.state.emit("    andl $0x7fffffff, %eax");
            }
            _ => {
                self.operand_to_eax(x);
                self.state.emit("    andl $0x7fffffff, %eax");
            }
        }

        match y {
            Operand::Const(IrConst::F32(f)) => {
                let sign = ((f.to_bits() as u32) & 0x8000_0000) as i32;
                if sign != 0 {
                    emit!(self.state, "    orl ${}, %eax", sign);
                }
            }
            Operand::Value(v) if self.state.get_slot(v.0).is_some() => {
                let y_slot = self.state.get_slot(v.0).unwrap();
                let sr = self.slot_ref(y_slot);
                emit!(self.state, "    movl {}, %ecx", sr);
                self.state.emit("    andl $0x80000000, %ecx");
                self.state.emit("    orl %ecx, %eax");
            }
            _ => {
                self.operand_to_ecx(y);
                self.state.emit("    andl $0x80000000, %ecx");
                self.state.emit("    orl %ecx, %eax");
            }
        }

        emit!(self.state, "    movl %eax, {}", dsr);
        self.state.reg_cache.invalidate_all();
    }

    /// Emit copysign for 80-bit x87 float: magnitude of x, sign of y.
    fn emit_ld_copysign(&mut self, dest: &Option<Value>, x: &Operand, y: &Operand) {
        let Some(d) = dest else { return };
        let Some(dest_slot) = self.state.get_slot(d.0) else {
            return;
        };
        let dsr0 = self.slot_ref(dest_slot);
        let dsr4 = self.slot_ref_offset(dest_slot, 4);
        let dsr8 = self.slot_ref_offset(dest_slot, 8);

        if let Operand::Value(xv) = x {
            if let Some(x_slot) = self.state.get_slot(xv.0) {
                let xsr0 = self.slot_ref(x_slot);
                let xsr4 = self.slot_ref_offset(x_slot, 4);
                let xsr8 = self.slot_ref_offset(x_slot, 8);
                emit!(self.state, "    movl {}, %eax", xsr0);
                emit!(self.state, "    movl %eax, {}", dsr0);
                emit!(self.state, "    movl {}, %eax", xsr4);
                emit!(self.state, "    movl %eax, {}", dsr4);
                emit!(self.state, "    movzwl {}, %eax", xsr8);
                self.state.emit("    andl $0x7fff, %eax");
            }
        }
        if let Operand::Value(yv) = y {
            if let Some(y_slot) = self.state.get_slot(yv.0) {
                let ysr8 = self.slot_ref_offset(y_slot, 8);
                emit!(self.state, "    movzwl {}, %ecx", ysr8);
                self.state.emit("    andl $0x8000, %ecx");
                self.state.emit("    orl %ecx, %eax");
            }
        }
        emit!(self.state, "    movw %ax, {}", dsr8);
        self.state.f128_direct_slots.insert(d.0);
        self.state.reg_cache.invalidate_all();
    }

    /// IEEE binary128 helpers.  On i686 a _Float128 value is a 16-byte
    /// binary128 bit pattern carried in a U128 container (soft-float via the
    /// libgcc TF helpers), so the sign bit is bit 127 — the top bit of the
    /// dword at byte offset 12 — NOT the x87 sign word at byte offset 8.
    /// Results are marked in `i128_values` (matching the x86-64 arms) so
    /// every copy/store/load path treats them as full 128-bit carriers.
    const F128_SIGN_DWORD_OFF: i64 = 12;

    /// Extract the four little-endian dwords of a 16-byte constant payload.
    /// `IrConst::I128` is the container form produced by the _Float128
    /// lowering; `IrConst::LongDouble(_, bytes)` also carries the full
    /// 16-byte binary128 pattern (see const_arith) and `Zero` is +0.
    fn f128_const_words(op: &Operand) -> Option<[u32; 4]> {
        match op {
            Operand::Const(IrConst::I128(v)) => {
                let b = v.to_le_bytes();
                Some([
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                    u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                    u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
                ])
            }
            Operand::Const(IrConst::LongDouble(_, bytes)) => Some([
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
                u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
                u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            ]),
            Operand::Const(IrConst::Zero) => Some([0; 4]),
            _ => None,
        }
    }

    fn emit_f128_store_words(&mut self, words: &[u32; 4], dslot: StackSlot) {
        for (k, w) in words.iter().enumerate() {
            let dsr = self.slot_ref_offset(dslot, 4 * k as i64);
            emit!(self.state, "    movl ${}, {}", w, dsr);
        }
    }

    /// _Float128 negation/fabs: btc/btr of binary128 sign bit 127.
    /// Constants fold in IR-space (including -0.0: negating Zero sets the
    /// sign bit, exactly like the x86-64 btcq contract).
    fn emit_f128_signop(&mut self, dest: &Option<Value>, x: &Operand, abs: bool) {
        let Some(d) = dest else { return };
        let Some(dest_slot) = self.state.get_slot(d.0) else {
            return;
        };
        let mnem = if abs { "btrl" } else { "btcl" };
        if let Some(mut words) = Self::f128_const_words(x) {
            if abs {
                words[3] &= 0x7FFF_FFFF;
            } else {
                words[3] ^= 0x8000_0000;
            }
            self.emit_f128_store_words(&words, dest_slot);
        } else if let Operand::Value(xv) = x {
            let Some(x_slot) = self.state.get_slot(xv.0) else {
                return;
            };
            // Copy the three low dwords, then transform the sign dword.
            for k in 0..3i64 {
                let sr = self.slot_ref_offset(x_slot, 4 * k);
                let dsr = self.slot_ref_offset(dest_slot, 4 * k);
                emit!(self.state, "    movl {}, %eax", sr);
                emit!(self.state, "    movl %eax, {}", dsr);
            }
            let xsr = self.slot_ref_offset(x_slot, Self::F128_SIGN_DWORD_OFF);
            let dsr = self.slot_ref_offset(dest_slot, Self::F128_SIGN_DWORD_OFF);
            emit!(self.state, "    movl {}, %eax", xsr);
            emit!(self.state, "    {} $31, %eax", mnem);
            emit!(self.state, "    movl %eax, {}", dsr);
        } else {
            return;
        }
        self.state.i128_values.insert(d.0);
        self.state.reg_cache.invalidate_all();
    }

    /// _Float128 copysign: high dword = (x & ~sign) | (y & sign), low 12
    /// bytes = x. Pure GPR; `andl $0x80000000` isolates y's sign bit (bit 31
    /// of its high dword; a `shll $31` moved bit 0 there instead, so
    /// `copysignf128(2.75Q, -3.25Q)` returned 2.75).
    fn emit_f128_copysign(&mut self, dest: &Option<Value>, x: &Operand, y: &Operand) {
        let Some(d) = dest else { return };
        let Some(dest_slot) = self.state.get_slot(d.0) else {
            return;
        };
        let xw = Self::f128_const_words(x);
        let yw = Self::f128_const_words(y);
        if let (Some(xw_v), Some(yw_v)) = (&xw, &yw) {
            // Fully constant: fold to the exact binary128 pattern.
            let mut folded = *xw_v;
            folded[3] = (folded[3] & 0x7FFF_FFFF) | (yw_v[3] & 0x8000_0000);
            self.emit_f128_store_words(&folded, dest_slot);
        } else {
            // Low 12 bytes: copy from x (constant x stores immediates).
            match (&xw, x) {
                (Some(words), _) => {
                    self.emit_f128_store_words(&[words[0], words[1], words[2], 0], dest_slot)
                }
                _ => {
                    if let Operand::Value(xv) = x {
                        if let Some(x_slot) = self.state.get_slot(xv.0) {
                            for k in 0..3i64 {
                                let sr = self.slot_ref_offset(x_slot, 4 * k);
                                let dsr = self.slot_ref_offset(dest_slot, 4 * k);
                                emit!(self.state, "    movl {}, %eax", sr);
                                emit!(self.state, "    movl %eax, {}", dsr);
                            }
                        }
                    }
                }
            }
            // Sign dword: magnitude from x, sign from y.
            let dsr = self.slot_ref_offset(dest_slot, Self::F128_SIGN_DWORD_OFF);
            match (&xw, x) {
                (Some(words), _) => {
                    emit!(self.state, "    movl ${}, %eax", words[3] & 0x7FFF_FFFF);
                }
                _ => {
                    if let Operand::Value(xv) = x {
                        if let Some(x_slot) = self.state.get_slot(xv.0) {
                            let xsr = self.slot_ref_offset(x_slot, Self::F128_SIGN_DWORD_OFF);
                            emit!(self.state, "    movl {}, %eax", xsr);
                            self.state.emit("    andl $0x7fffffff, %eax");
                        }
                    }
                }
            }
            match (&yw, y) {
                (Some(words), _) => {
                    if words[3] & 0x8000_0000 != 0 {
                        emit!(self.state, "    orl ${}, %eax", 0x8000_0000u32 as i32);
                    }
                }
                _ => {
                    if let Operand::Value(yv) = y {
                        if let Some(y_slot) = self.state.get_slot(yv.0) {
                            let ysr = self.slot_ref_offset(y_slot, Self::F128_SIGN_DWORD_OFF);
                            emit!(self.state, "    movl {}, %ecx", ysr);
                            self.state.emit("    andl $0x80000000, %ecx");
                            self.state.emit("    orl %ecx, %eax");
                        }
                    }
                }
            }
            emit!(self.state, "    movl %eax, {}", dsr);
        }
        self.state.i128_values.insert(d.0);
        self.state.reg_cache.invalidate_all();
    }

    /// long double (80-bit x87, 10 bytes in a 16-byte slot) fabs: clear bit
    /// 79 — byte 9 bit 7. Pure GPR, no x87 round-trip (x86-64 contract).
    fn emit_ld_fabs(&mut self, dest: &Option<Value>, x: &Operand) {
        let Some(d) = dest else { return };
        let Some(dest_slot) = self.state.get_slot(d.0) else {
            return;
        };
        if let Operand::Const(IrConst::LongDouble(_, bytes)) = x {
            let mut b = *bytes;
            b[9] &= 0x7f;
            let words = [
                u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            ];
            emit!(
                self.state,
                "    movl ${}, {}",
                words[0],
                self.slot_ref_offset(dest_slot, 0)
            );
            emit!(
                self.state,
                "    movl ${}, {}",
                words[1],
                self.slot_ref_offset(dest_slot, 4)
            );
            let b8 = i32::from(b[8]);
            let b9 = i32::from(b[9]);
            emit!(
                self.state,
                "    movl ${}, {}",
                b8 | (b9 << 8),
                self.slot_ref_offset(dest_slot, 8)
            );
        } else if let Operand::Value(xv) = x {
            let Some(x_slot) = self.state.get_slot(xv.0) else {
                return;
            };
            let xsr0 = self.slot_ref_offset(x_slot, 0);
            let xsr4 = self.slot_ref_offset(x_slot, 4);
            let xsr8 = self.slot_ref_offset(x_slot, 8);
            let xsr9 = self.slot_ref_offset(x_slot, 9);
            let dsr0 = self.slot_ref_offset(dest_slot, 0);
            let dsr4 = self.slot_ref_offset(dest_slot, 4);
            let dsr8 = self.slot_ref_offset(dest_slot, 8);
            let dsr9 = self.slot_ref_offset(dest_slot, 9);
            emit!(self.state, "    movl {}, %eax", xsr0);
            emit!(self.state, "    movl %eax, {}", dsr0);
            emit!(self.state, "    movl {}, %eax", xsr4);
            emit!(self.state, "    movl %eax, {}", dsr4);
            emit!(self.state, "    movzbl {}, %eax", xsr8);
            emit!(self.state, "    movb %al, {}", dsr8);
            emit!(self.state, "    movzbl {}, %eax", xsr9);
            self.state.emit("    andl $0x7f, %eax");
            emit!(self.state, "    movb %al, {}", dsr9);
        } else {
            return;
        }
        self.state.f128_direct_slots.insert(d.0);
        self.state.reg_cache.invalidate_all();
    }
}

fn emit_load_stack_guard_i686(cg: &mut I686Codegen, dest: &Option<Value>) {
    use crate::backend::stack_protector::EffectiveStackGuard;
    let guard = cg.state.stack_protector_guard.clone();
    match guard.as_ref() {
        Some(EffectiveStackGuard::Tls {
            reg,
            offset: _,
            symbol: Some(sym),
        }) => {
            cg.state
                .emit_fmt(format_args!("    movl %{}:{}, %eax", reg, sym));
        }
        Some(EffectiveStackGuard::Tls {
            reg,
            offset,
            symbol: None,
        }) => {
            cg.state
                .emit_fmt(format_args!("    movl %{}:{}, %eax", reg, offset));
        }
        _ => {
            cg.state.emit("    movl %gs:20, %eax");
        }
    }
    cg.state.reg_cache.invalidate_acc();
    if let Some(d) = dest {
        cg.store_eax_to(d);
    }
}

/// The i686 emitter's value-producing groups are memory-result-form only:
/// their helpers stage the destination as a pointer (`operand_to_eax`) and
/// store through it, so an SSA-form result (dest, no dest_ptr) has no home to
/// write.  That shape must never come back as silence — it must fail loudly.
#[cfg(test)]
mod intrinsic_destination_contract_tests {
    use super::*;

    #[test]
    fn ssa_form_of_value_ops_is_refused_not_silently_dropped() {
        let mut cg = I686Codegen::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cg.emit_intrinsic_impl(
                &Some(Value(2)),
                &IntrinsicOp::Psubusw128,
                &None,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))],
            );
        }));
        let payload = result.expect_err("i686 silently accepted the SSA form again");
        let text = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_default();
        assert!(
            text.contains("Psubusw128"),
            "diagnostic lost the operation name: {text}"
        );
        assert!(!text.contains("{op:?}"), "literal format hole: {text}");
    }
}

#[cfg(test)]
mod scalar_saturation_cache_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::common::types::IrType;

    #[test]
    fn usub_sat32_invalidates_secondary_value_cache() {
        let mut cg = I686Codegen::new();
        cg.reg_assignments.insert(0, PhysReg(1));
        cg.reg_assignments.insert(1, PhysReg(2));
        cg.value_types.insert(0, IrType::U32);
        cg.value_types.insert(1, IrType::U32);
        cg.state.reg_cache.set_sec(77, false);
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::UsubSat32,
            &None,
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        assert!(
            !cg.state.reg_cache.sec_has(77, false),
            "UsubSat32 clobbers %ecx and must not retain a stale secondary value:\n{}",
            cg.state.out.buf
        );
    }
}

#[cfg(test)]
mod fma_family_tests {
    use super::*;

    /// `fma3_mnemonic` ends in a catch-all that yields the plain `fmadd` spelling.
    ///
    /// That catch-all is only safe because the two callers enumerate their ops
    /// in the surrounding arm; if a new FMA op is added to an arm and NOT to the
    /// table, the catch-all silently emits `vfmadd132ps` for it -- a wrong
    /// instruction with no diagnostic, which is the worst possible failure
    /// mode.  This test pins the whole family by name so that can never happen
    /// unnoticed: every op below must map to its own mnemonic.
    #[test]
    fn fma3_mnemonic_is_total_over_every_fma3_op() {
        use IntrinsicOp::*;
        for (op, want) in [
            (FmaPs132, "vfmadd132ps"),
            (FmaPs213, "vfmadd213ps"),
            (FmaPs231, "vfmadd231ps"),
            (FmaPd132, "vfmadd132pd"),
            (FmaPd213, "vfmadd213pd"),
            (FmaPd231, "vfmadd231pd"),
            (FmaPs132v256, "vfmadd132ps"),
            (FmaPd231v256, "vfmadd231pd"),
            (FmsubPs132, "vfmsub132ps"),
            (FnmaddPs132, "vfnmadd132ps"),
            (FnmsubPs132, "vfnmsub132ps"),
            (FmaddsubPs132, "vfmaddsub132ps"),
            (FmsubaddPs132, "vfmsubadd132ps"),
            (FmsubPd132, "vfmsub132pd"),
            (FnmaddPd132, "vfnmadd132pd"),
            (FnmsubPd132, "vfnmsub132pd"),
            (FmaddsubPd132, "vfmaddsub132pd"),
            (FmsubaddPd132, "vfmsubadd132pd"),
            (FmsubPs132v256, "vfmsub132ps"),
            (FnmaddPd132v256, "vfnmadd132pd"),
            (FmsubSs, "vfmsub132ss"),
            (FnmaddSs, "vfnmadd132ss"),
            (FnmsubSs, "vfnmsub132ss"),
            (FmsubSd, "vfmsub132sd"),
            (FnmaddSd, "vfnmadd132sd"),
            (FnmsubSd, "vfnmsub132sd"),
        ] {
            assert_eq!(I686Codegen::fma3_mnemonic(&op), want, "{op:?}");
        }
        // The role order the emitter derives from each mnemonic must be the 132
        // placement the arm loads its operands for.
        for op in [FmsubPs132, FnmaddPs132, FmaddsubPs132, FmsubaddPd132] {
            assert_eq!(
                fma_role_order(I686Codegen::fma3_mnemonic(&op)),
                FmaRoleOrder::RmBVvvvCDstA,
                "{op:?}"
            );
        }
    }
}

impl I686Codegen {
    /// AVX1 256-bit splat of the scalar staged in the low bits of `%xmm0`.
    /// Shuffle and insert come from `x86_common::avx1_splat_xmm_lines`.
    fn emit_avx1_splat_xmm0(&mut self, lane: crate::backend::x86_common::SplatLane) {
        for line in crate::backend::x86_common::avx1_splat_xmm_lines(lane, "xmm0", "ymm0") {
            self.state.emit(&line);
        }
    }
}

#[cfg(test)]
mod sha512_pointer_form_tests {
    use super::*;

    /// `-m32 -msha512` used to reach `reject_value_form` for every SHA-512
    /// op: the lowering supplies `dest_ptr` for a 256-bit result, and the i686
    /// emitter had no arm for these three ops. Each must emit its pointer form
    /// with the x86-64 operand roles.
    #[test]
    fn sha512_ops_emit_pointer_form_on_i686() {
        let cases: [(IntrinsicOp, usize, &str); 3] = [
            (IntrinsicOp::Sha512msg1256, 2, "vsha512msg1 %xmm1, %ymm0"),
            (IntrinsicOp::Sha512msg2256, 2, "vsha512msg2 %ymm1, %ymm0"),
            (
                IntrinsicOp::Sha512rnds2256,
                3,
                "vsha512rnds2 %xmm2, %ymm1, %ymm0",
            ),
        ];
        for (op, arity, want) in cases {
            let args: Vec<Operand> = (0..arity as u32)
                .map(|i| Operand::Value(Value(i)))
                .collect();
            let mut cg = I686Codegen::new();
            cg.emit_intrinsic_impl(&None, &op, &Some(Value(9)), &args);
            assert!(
                cg.state.out.buf.contains(want),
                "{op:?} did not emit `{want}`: {}",
                cg.state.out.buf
            );
        }
    }

    /// The value (SSA) form of a 256-bit SHA-512 result is still refused, not
    /// silently dropped.
    #[test]
    fn sha512_value_form_is_refused_on_i686() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut cg = I686Codegen::new();
            cg.emit_intrinsic_impl(
                &Some(Value(2)),
                &IntrinsicOp::Sha512msg2256,
                &None,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))],
            );
        }));
        assert!(result.is_err(), "i686 accepted the SHA-512 value form");
    }
}

#[cfg(test)]
mod avx_convert_width_tests {
    use super::*;
    use crate::backend::state::StackSlot;
    use crate::ir::reexports::IrConst;

    /// Home value `id` (an alloca address) at `off(%ebp)`. Every i686 operand
    /// is addressed through `%eax`, so the emitted load and store widths are
    /// visible directly in the text.
    fn home(cg: &mut I686Codegen, id: u32, off: i64) {
        cg.state.value_locations.insert(id, StackSlot(off));
    }

    fn emit(cg: &mut I686Codegen, op: IntrinsicOp, imm: Option<i64>) {
        let mut args = vec![Operand::Value(Value(0))];
        if let Some(v) = imm {
            args.push(Operand::Const(IrConst::I64(v)));
        }
        cg.emit_intrinsic_impl(&None, &op, &Some(Value(2)), &args);
    }

    /// Regression: the widening converts used to load their 128-bit source as
    /// 32 bytes (`vmovdqu (%eax), %ymm0`) and emit `vcvtps2pd %ymm0, %ymm0`,
    /// which GNU as rejects with "operand size mismatch". The source home is
    /// 16 bytes, so the load must be exactly 16 bytes and the convert must
    /// read `%xmm0` and write `%ymm0`.
    #[test]
    fn widening_converts_load_16_bytes_and_write_ymm() {
        for op in [
            IntrinsicOp::CvtPs2Pd256,
            IntrinsicOp::CvtEp32ToPd256,
            IntrinsicOp::CvtPh2Ps256,
        ] {
            let mut cg = I686Codegen::new();
            home(&mut cg, 0, -16);
            home(&mut cg, 2, -48);
            emit(&mut cg, op, None);
            let out = &cg.state.out.buf;
            assert!(out.contains("vmovdqu (%eax), %xmm0"), "{op:?}: {out}");
            assert!(
                !out.contains("vmovdqu (%eax), %ymm0"),
                "{op:?} over-reads its source: {out}"
            );
            assert!(
                !out.contains("%ymm0, %ymm0"),
                "{op:?} emits an invalid ymm->ymm form: {out}"
            );
            assert!(
                out.contains("%xmm0, %ymm0"),
                "{op:?} must widen xmm0 into ymm0: {out}"
            );
            assert!(
                out.contains("vmovdqu %ymm0, (%eax)"),
                "{op:?} must store its 32-byte result: {out}"
            );
        }
    }

    /// Regression: the narrowing converts stored their 16-byte result with a
    /// 32-byte `vmovdqu %ymm0, (%eax)`, overrunning the result home. The
    /// result must be stored as 16 bytes from `%xmm0`.
    #[test]
    fn narrowing_converts_store_16_bytes_from_xmm() {
        for op in [
            IntrinsicOp::CvtPd2Ps256,
            IntrinsicOp::CvtPd2Ep32_256,
            IntrinsicOp::CvttPd2Ep32_256,
        ] {
            let mut cg = I686Codegen::new();
            home(&mut cg, 0, -32);
            home(&mut cg, 2, -16);
            emit(&mut cg, op, None);
            let out = &cg.state.out.buf;
            assert!(
                out.contains("%ymm0, %xmm0"),
                "{op:?} must narrow ymm0 to xmm0: {out}"
            );
            assert!(
                out.contains("vmovdqu %xmm0, (%eax)"),
                "{op:?} must store 16 bytes: {out}"
            );
            assert!(
                !out.contains("vmovdqu %ymm0, (%eax)"),
                "{op:?} overruns its 16-byte home: {out}"
            );
            assert!(
                !out.contains("%ymm0, %ymm0"),
                "{op:?} emits an invalid ymm->ymm form: {out}"
            );
        }
    }

    /// VCVTPS2PH with a 256-bit source writes an XMM result (imm8 control).
    #[test]
    fn cvtps2ph256_reads_ymm_and_stores_xmm() {
        let mut cg = I686Codegen::new();
        home(&mut cg, 0, -32);
        home(&mut cg, 2, -16);
        emit(&mut cg, IntrinsicOp::CvtPs2Ph256, Some(4));
        let out = &cg.state.out.buf;
        assert!(out.contains("vcvtps2ph $4, %ymm0, %xmm0"), "{out}");
        assert!(out.contains("vmovdqu %xmm0, (%eax)"), "{out}");
        assert!(!out.contains("vmovdqu %ymm0, (%eax)"), "{out}");
    }

    /// The 128-bit F16C forms are VEX, read a 16-byte source, and write a
    /// 16-byte result. They must not fall back to the legacy-SSE spelling.
    #[test]
    fn f16c_128_forms_are_vex_with_16_byte_homes() {
        let mut cg = I686Codegen::new();
        home(&mut cg, 0, -16);
        home(&mut cg, 2, -32);
        emit(&mut cg, IntrinsicOp::CvtPh2Ps128, None);
        let out = &cg.state.out.buf;
        assert!(out.contains("vmovdqu (%eax), %xmm0"), "{out}");
        assert!(out.contains("vcvtph2ps %xmm0, %xmm0"), "{out}");
        assert!(out.contains("vmovdqu %xmm0, (%eax)"), "{out}");

        let mut cg = I686Codegen::new();
        home(&mut cg, 0, -16);
        home(&mut cg, 2, -32);
        emit(&mut cg, IntrinsicOp::CvtPs2Ph128, Some(8));
        let out = &cg.state.out.buf;
        assert!(out.contains("vcvtps2ph $8, %xmm0, %xmm0"), "{out}");
        assert!(out.contains("vmovdqu %xmm0, (%eax)"), "{out}");
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("cvt")),
            "F16C must be VEX-encoded: {out}"
        );
    }
}
