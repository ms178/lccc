//! AVX/AVX2 memory intrinsics that touch memory without ordinary cache
//! semantics: the non-temporal stores (`vmovnt*`), the streaming load
//! (`vmovntdqa`), and the sign-bit-masked loads and stores (`vmaskmov*` /
//! `vpmaskmov*`).
//!
//! Register discipline (shared with `intrinsics_simd.rs`):
//! - Each emitter first commits any deferred vector store and invalidates
//!   the vector peephole, so no cached register can alias the memory the
//!   instruction touches.
//! - The data operands are staged in the reserved scratch pair (`%xmm0`/
//!   `%xmm1` or `%ymm0`/`%ymm1`). The 256-bit operand loads go through
//!   `avx_load_arg_to`, which may read 32 bytes; the 128-bit operands go
//!   through `vex128_source`, which reads exactly 16 bytes.
//! - Only the pointer is dereferenced, and only by the instruction that
//!   the mask governs (`vmaskmov`), so masked-off lanes never fault.
//! - The non-temporal and masked stores write user memory, so they
//!   invalidate the vector peephole afterwards: a later load from that
//!   address must not be forwarded from a register cache.

use super::emit::X86Codegen;
use crate::ir::reexports::{IntrinsicOp, Operand, Value};

impl X86Codegen {
    /// `vmovntdq`/`vmovntpd`/`vmovntps` of a 256-bit value to `(ptr)`.
    /// The VEX.256 streaming store faults unless the destination is 32-byte
    /// aligned; the front end's `_mm256_stream_*` contract puts that
    /// requirement on the caller, exactly as GCC and Clang do.
    pub(super) fn emit_avx_movnt_256(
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
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.avx_load_arg_to(&args[0], "ymm0");
        self.value_to_reg(ptr, "rax");
        self.state
            .emit_fmt(format_args!("    {} %ymm0, (%rax)", inst));
        self.state.invalidate_vec_peephole();
    }

    /// `movntdqa` (SSE4.1, 128-bit) and `vmovntdqa` (AVX2, 256-bit): a
    /// non-temporal load from `(ptr)` into the result. The source must be
    /// 16- or 32-byte aligned respectively.
    pub(super) fn emit_movntdqa(
        &mut self,
        op: &IntrinsicOp,
        dest: &Option<Value>,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        let Some(dst) = dest_ptr.as_ref().or(dest.as_ref()) else {
            return;
        };
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.operand_to_reg(&args[0], "rax");
        if matches!(op, IntrinsicOp::Movntdqa256) {
            // Only routed here under AVX2 (lowering gate), so VEX is implied.
            self.state.emit("    vmovntdqa (%rax), %ymm0");
            self.avx_store_dest(dst);
        } else if self.vex128() {
            // Emit the VEX.128 form directly under -mavx. Relying on the
            // text-level `vex_promote` rewrite would leave legacy SSE whenever
            // that pass declines (its upper-state soundness rule).
            self.state.emit("    vmovntdqa (%rax), %xmm0");
            self.vex128_commit_dest(dst, None);
        } else {
            self.state.emit("    movntdqa (%rax), %xmm0");
            self.sse_store_dest(dst, "xmm0");
        }
    }

    /// A vector register bank no live assignment or claim owns (banks 2+;
    /// banks 0/1 are the reserved scratch pair).  The masked load parks its
    /// mask operand in one and CLAIMS it, so the paired masked store reuses
    /// the register instead of reloading from the mask's multi-use stack
    /// home — the read-back of that home is a same-address store→load
    /// forwarding chain that serialises the whole loop.
    fn maskmov_free_vec_reg(&self) -> Option<&'static str> {
        use super::emit::{is_xmm_reg, phys_reg_name_256};
        use crate::backend::state::vector_reg_bank;
        let mut used = [false; 16];
        used[0] = true;
        used[1] = true;
        for reg in self.reg_assignments.values() {
            if is_xmm_reg(*reg) {
                used[vector_reg_bank(phys_reg_name_256(*reg)) as usize] = true;
            }
        }
        for held in self.state.vec_live_regs.values() {
            used[vector_reg_bank(held) as usize] = true;
        }
        (2..16u32)
            .rev()
            .find(|&b| !used[b as usize])
            .map(|b| phys_reg_name_256(crate::backend::regalloc::PhysReg((18 + b) as u8)))
    }

    /// `vmaskmov{ps,pd}` / `vpmaskmov{d,q}`, load and store forms.
    ///
    /// Two arg shapes per the IR contract (`src/ir/intrinsics.rs`):
    ///
    /// * **Stream form** (the vectorizer's lowered map ops): load
    ///   `args = [mask, base, byte_iv, (const_disp)]`, store `dest_ptr =
    ///   Some(base)` with `args = [mask, value, base, byte_iv, (const_disp)]`.
    ///   The address is the `(base, byte_iv)` SIB pair — one operand, no LEA
    ///   materialisation (`vec_mem_operand` folds a constant `const_disp`).
    /// * **Compact form** (the C `_mm256_maskload_ps` / `_mm256_maskstore_ps`
    ///   intrinsics): load `args = [ptr, mask]`, store `dest_ptr = Some(ptr)`
    ///   with `args = [mask, value]`.
    ///
    /// Masked-off lanes are never read/written and cannot fault; an all-false
    /// mask performs no memory operation at all.
    ///
    /// Register discipline: the mask resolves to its live/claimed register or
    /// `%xmm1`/`%ymm1`, the value likewise or `%xmm0`/`%ymm0` (the canonical
    /// dest scratch the load form writes).  Only `flush_pending_vec_store_impl`
    /// runs on entry — the previous `invalidate_vec_peephole` call here wiped
    /// the very claims (`vec_live_regs` / `vec_last_store_reg`) that let the
    /// mask and value stay in registers across the masked op, forcing a
    /// stack-home round trip per iteration (the condstore map's spill
    /// defect).  A memory *write* still invalidates afterwards: home-slot
    /// assumptions may not survive a store.
    pub(super) fn emit_avx_maskmov(
        &mut self,
        op: &IntrinsicOp,
        dest: &Option<Value>,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        let Some((mnemonic, width, is_store)) = op.vmaskmov_form() else {
            return;
        };
        if is_store {
            let Some(ptr) = dest_ptr.clone() else { return };
            // RESOLUTION ORDER MATTERS: the value is almost always the
            // previous masked load's result, alive only in the register
            // cache (`pending_vec_store` / `vec_last_store_*`).  Resolving
            // the mask first would spill that scratch cache (its reload is
            // a scratch write) and the value would then fall back to a
            // stack-home reload — the condstore map's per-iteration round
            // trip.  Value first consumes the record directly.
            if args.len() >= 4 {
                // Stream form: [mask, value, base, byte_iv, (disp)]. The
                // vectorizer guarantees `ptr` == `args[2]` (the base); the
                // memory operand is built from the SIB pair either way.
                let mut mask_reg: &'static str = "ymm1";
                if width == 32 {
                    self.avx_load_arg_to(&args[1], "ymm0");
                    if let Operand::Value(mv) = &args[0] {
                        if let Some(held) = self.state.vec_live_ymm(mv.0) {
                            mask_reg = held;
                        } else {
                            self.avx_load_arg_to(&args[0], "ymm1");
                        }
                    } else {
                        self.avx_load_arg_to(&args[0], "ymm1");
                    }
                } else {
                    self.vex128_source(&args[1], "xmm0");
                    self.vex128_source(&args[0], "xmm1");
                }
                self.flush_pending_vec_store_impl();
                let disp = Self::vec_disp_arg(args, 4);
                let mem = self.vec_mem_operand(&args[2], &args[3], disp);
                if width == 32 {
                    self.state.emit_fmt(format_args!(
                        "    {} %ymm0, %{}, {}",
                        mnemonic, mask_reg, mem
                    ));
                } else {
                    self.state
                        .emit_fmt(format_args!("    {} %xmm0, %xmm1, {}", mnemonic, mem));
                }
                self.state.invalidate_vec_peephole();
                return;
            }
            // Compact form: [mask, value], the whole address in `dest_ptr`.
            // Value first, mask second (same scratch-cache rule).
            let (mask, value) = if width == 32 {
                self.avx_load_arg_to(&args[1], "ymm0");
                self.avx_load_arg_to(&args[0], "ymm1");
                ("%ymm1".to_string(), "%ymm0".to_string())
            } else {
                let value = self.vex128_source(&args[1], "xmm0");
                let mask = self.vex128_source(&args[0], "xmm1");
                (mask, value)
            };
            self.flush_pending_vec_store_impl();
            self.value_to_reg(&ptr, "rax");
            self.state
                .emit_fmt(format_args!("    {} {}, {}, (%rax)", mnemonic, value, mask));
            self.state.invalidate_vec_peephole();
            return;
        }
        let Some(dst) = dest_ptr.as_ref().or(dest.as_ref()).cloned() else {
            return;
        };
        if args.len() >= 3 {
            // Stream form: [mask, base, byte_iv, (disp)].  The mask resolves
            // through the register cache first (its producer just claimed
            // the scratch record), then the memory read flushes any pending
            // deferred store (lazy-flush soundness rule) before the
            // vmaskmov touches memory.
            let mut mask_reg: &'static str = "ymm1";
            if width == 32 {
                if let Operand::Value(mv) = &args[0] {
                    if let Some(held) = self.state.vec_live_ymm(mv.0) {
                        mask_reg = held;
                    } else {
                        // Park the mask in its allocated home or a free
                        // claimable bank and claim it there: the paired
                        // masked store then reuses the register (no reload
                        // from the mask's stack home).
                        let target = self
                            .reg_assignments
                            .get(&mv.0)
                            .copied()
                            .filter(|r| super::emit::is_xmm_reg(*r))
                            .map(|r| super::emit::phys_reg_name_256(r))
                            .or_else(|| self.maskmov_free_vec_reg())
                            .unwrap_or("ymm1");
                        self.avx_load_arg_to(&args[0], target);
                        if target != "ymm1" {
                            self.state.vec_claim_live_reg(mv.0, target);
                        }
                        mask_reg = target;
                    }
                } else {
                    self.avx_load_arg_to(&args[0], "ymm1");
                }
            } else {
                self.vex128_source(&args[0], "xmm1");
            }
            self.flush_pending_vec_store_impl();
            let disp = Self::vec_disp_arg(args, 3);
            let mem = self.vec_mem_operand(&args[1], &args[2], disp);
            if width == 32 {
                self.state.emit_fmt(format_args!(
                    "    {} {}, %{}, %ymm0",
                    mnemonic, mem, mask_reg
                ));
                self.avx_store_dest(&dst);
            } else {
                self.state
                    .emit_fmt(format_args!("    {} {}, %xmm1, %xmm0", mnemonic, mem));
                self.vex128_commit_dest(&dst, None);
            }
            return;
        }
        // Compact form: [ptr, mask].
        if width == 32 {
            self.avx_load_arg_to(&args[1], "ymm1");
        } else {
            self.vex128_source(&args[1], "xmm1");
        }
        self.flush_pending_vec_store_impl();
        if width == 32 {
            self.operand_to_reg(&args[0], "rax");
            self.state
                .emit_fmt(format_args!("    {} (%rax), %ymm1, %ymm0", mnemonic));
            self.avx_store_dest(&dst);
        } else {
            self.operand_to_reg(&args[0], "rax");
            self.state
                .emit_fmt(format_args!("    {} (%rax), %xmm1, %xmm0", mnemonic));
            self.vex128_commit_dest(&dst, None);
        }
    }
}
