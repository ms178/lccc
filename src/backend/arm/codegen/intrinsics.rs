//! AArch64 NEON/SIMD intrinsic emission and F128 (quad-precision) soft-float helpers.
//!
//! NEON intrinsics: SSE-equivalent operations via 128-bit NEON instructions.
//! F128: IEEE 754 binary128 via compiler-rt/libgcc soft-float libcalls.

use super::emit::{ArmCodegen, arm_fp_name, arm_vector_name, callee_saved_name, is_arm_fp_phys};
use crate::backend::common::checked_vec_control;
use crate::backend::traits::ArchCodegen;
use crate::common::types::IrType;
use crate::ir::reexports::{IntrinsicOp, Operand, Value};

impl ArmCodegen {
    /// If `val_id` is register-allocated to a NEON register, return its 128-bit
    /// `vN` name (allocator IDs 40..55 map to v16..v31).
    fn assigned_vector_reg(&self, val_id: u32) -> Option<String> {
        self.reg_assignments.get(&val_id).and_then(|&phys| {
            if is_arm_fp_phys(phys) {
                Some(arm_vector_name(phys))
            } else {
                None
            }
        })
    }

    /// Make a 128-bit vector operand available in a NEON register and return
    /// its `vN` name: the assigned register when the value is register-allocated,
    /// otherwise the value is loaded from its stack slot into `qreg`.
    fn load_vector_value_128(&mut self, op: &Operand, qreg: &str) -> String {
        if let Operand::Value(v) = op {
            if let Some(name) = self.assigned_vector_reg(v.0) {
                return name;
            }
            if let Some(slot) = self.state.get_slot(v.0) {
                self.emit_load_from_sp(qreg, slot.0, "ldr");
            }
        }
        qreg.replacen('q', "v", 1)
    }

    fn store_vector_value_128(&mut self, dest: &Value, qreg: &str) {
        self.state.vector_values.insert(dest.0);
        if let Some(name) = self.assigned_vector_reg(dest.0) {
            let src = qreg.replacen('q', "v", 1);
            self.state
                .emit_fmt(format_args!("    mov {}.16b, {}.16b", name, src));
        } else if let Some(slot) = self.state.get_slot(dest.0) {
            self.emit_store_to_sp(qreg, slot.0, "str");
        }
    }

    /// The register an accumulating NEON instruction (`fmla`, `smlal`,
    /// `sadalp`: Vd is read and written) computes in for `dest`: the
    /// destination's own register, unless staging the accumulator there
    /// would clobber one of the instruction's other inputs `others` before
    /// it reads them.  The allocator may give a destination the home of an
    /// operand that dies at this instruction, so `mov dest, acc` (or the
    /// `fneg` of a negated accumulator) is only safe when the destination
    /// holds none of them -- or when there is no staging write at all
    /// (`dest` already holds the accumulator, not negated).  `None`: compute
    /// in the v0 scratch, which no allocated value and no other operand of
    /// these instructions occupies (operands load into v1/v2).
    fn neon_accumulator_home(
        &self,
        dest: &Value,
        acc: &str,
        others: &[&str],
        negate_acc: bool,
    ) -> Option<String> {
        let name = self.assigned_vector_reg(dest.0)?;
        let staging_is_noop = name == acc && !negate_acc;
        (staging_is_noop || !others.contains(&name.as_str())).then_some(name)
    }

    /// Emit an accumulating NEON instruction for `dest`: stage the
    /// accumulator `acc` in the home `neon_accumulator_home` picks (a copy,
    /// or `fneg` with arrangement `negate_acc` when the operation subtracts
    /// it), emit `insn(home)`, and move the result to `dest` when the home
    /// is the scratch.
    fn emit_neon_accumulate(
        &mut self,
        dest: &Value,
        acc: &str,
        others: &[&str],
        negate_acc: Option<&str>,
        insn: impl FnOnce(&str) -> String,
    ) {
        let home = self.neon_accumulator_home(dest, acc, others, negate_acc.is_some());
        let reg = home.clone().unwrap_or_else(|| "v0".to_string());
        match negate_acc {
            Some(arr) => self
                .state
                .emit_fmt(format_args!("    fneg {reg}.{arr}, {acc}.{arr}")),
            None if reg != acc => self
                .state
                .emit_fmt(format_args!("    mov {reg}.16b, {acc}.16b")),
            None => {}
        }
        let text = insn(&reg);
        self.state.emit(&text);
        if home.is_some() {
            self.state.vector_values.insert(dest.0);
        } else {
            self.store_vector_value_128(dest, "q0");
        }
    }

    /// Lower the packed fused multiply-add family, args = [a, b, acc].
    fn emit_neon_fused_multiply_add(&mut self, dest: &Value, op: &IntrinsicOp, args: &[Operand]) {
        let (arr, subtract_product, negate_acc) = match op {
            IntrinsicOp::VecFmaF64x2 => ("2d", false, false),
            IntrinsicOp::VecFnmaF64x2 => ("2d", true, false),
            IntrinsicOp::VecFmsF64x2 => ("2d", false, true),
            IntrinsicOp::VecFnmsF64x2 => ("2d", true, true),
            IntrinsicOp::VecFmaF32x4 => ("4s", false, false),
            IntrinsicOp::VecFnmaF32x4 => ("4s", true, false),
            IntrinsicOp::VecFmsF32x4 => ("4s", false, true),
            _ => ("4s", true, true),
        };
        let a = self.load_vector_value_128(&args[0], "q1");
        let b = self.load_vector_value_128(&args[1], "q2");
        let acc = self.load_vector_value_128(&args[2], "q0");
        let mnemonic = if subtract_product { "fmls" } else { "fmla" };
        self.emit_neon_accumulate(dest, &acc, &[&a, &b], negate_acc.then_some(arr), |home| {
            format!("    {mnemonic} {home}.{arr}, {a}.{arr}, {b}.{arr}")
        });
    }

    pub(super) fn emit_neon_binary_128(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        neon_inst: &str,
    ) {
        // Load first 128-bit operand pointer into x0, then load q0
        self.operand_to_x0(&args[0]);
        self.state.emit("    ldr q0, [x0]");
        // Load second 128-bit operand pointer into x1, then load q1
        match &args[1] {
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    if self.state.is_alloca(v.0) {
                        self.emit_alloca_addr("x1", v.0, slot.0);
                    } else {
                        self.emit_load_from_sp("x1", slot.0, "ldr");
                    }
                }
            }
            Operand::Const(_) => {
                self.operand_to_x0(&args[1]);
                self.state.emit("    mov x1, x0");
            }
        }
        self.state.emit("    ldr q1, [x1]");
        // Apply the binary NEON operation
        self.state
            .emit_fmt(format_args!("    {} v0.16b, v0.16b, v1.16b", neon_inst));
        // Store result to dest_ptr
        self.load_ptr_to_reg(dest_ptr, "x0");
        self.state.emit("    str q0, [x0]");
    }

    /// Store a scalar result from x0 (or w0) into the dest stack slot.
    fn store_scalar_dest(&mut self, dest: &Option<Value>, reg: &str) {
        if let Some(d) = dest {
            if let Some(slot) = self.state.get_slot(d.0) {
                self.emit_store_to_sp(reg, slot.0, "str");
            }
        }
    }

    /// Emit a unary F64 operation: apply `op_inst` with the operand in d0, store result.
    /// Register-aware: reads/writes allocated FP registers directly when present.
    fn emit_f64_unary_neon(&mut self, dest: &Option<Value>, args: &[Operand], op_inst: &str) {
        // When the dest has an FP register, compute straight into it.
        let dest_reg = dest.and_then(|d| {
            self.reg_assignments.get(&d.0).and_then(|&phys| {
                if is_arm_fp_phys(phys) {
                    Some(arm_fp_name(phys, IrType::F64))
                } else {
                    None
                }
            })
        });
        if let Some(dreg) = dest_reg {
            let src = self.float_operand_reg(&args[0], IrType::F64, "d0");
            self.state
                .emit_fmt(format_args!("    {} {}, {}", op_inst, dreg, src));
            return;
        }
        self.float_operand_to_reg(&args[0], IrType::F64, "d0");
        self.state.emit_fmt(format_args!("    {} d0, d0", op_inst));
        if let Some(d) = dest {
            self.store_float_reg(d, IrType::F64, "d0");
        }
    }

    /// Emit a unary F32 operation: apply `op_inst` straight into the dest's
    /// FP register when it has one (as `emit_f64_unary_neon` does), else
    /// with the operand in s0, then store the result.
    fn emit_f32_unary_neon(&mut self, dest: &Option<Value>, args: &[Operand], op_inst: &str) {
        let dest_reg = dest.and_then(|d| {
            self.reg_assignments
                .get(&d.0)
                .copied()
                .filter(|&phys| is_arm_fp_phys(phys))
                .map(|phys| arm_fp_name(phys, IrType::F32))
        });
        if let Some(dreg) = dest_reg {
            let src = self.float_operand_reg(&args[0], IrType::F32, "s0");
            self.state
                .emit_fmt(format_args!("    {} {}, {}", op_inst, dreg, src));
            return;
        }
        self.float_operand_to_reg(&args[0], IrType::F32, "s0");
        self.state.emit_fmt(format_args!("    {} s0, s0", op_inst));
        if let Some(d) = dest {
            self.store_float_reg(d, IrType::F32, "s0");
        }
    }

    /// The dest's FP register (`dN`/`sN`) when it has one.
    fn fp_dest_reg(&self, dest: &Option<Value>, ty: IrType) -> Option<String> {
        dest.and_then(|d| {
            self.reg_assignments
                .get(&d.0)
                .copied()
                .filter(|&phys| is_arm_fp_phys(phys))
                .map(|phys| arm_fp_name(phys, ty))
        })
    }

    /// `copysign(x, y)`: x's magnitude under y's sign as one bit select,
    /// `bif out, y, mask` with mask = every bit but the sign (Clang's
    /// sequence).  The integer form crossed to x0/x1 and back: 8
    /// instructions plus moves.  The mask is `mvni v2.4s, #0x80, lsl #24`
    /// (0x7fffffff) for F32 and all-ones with each lane's sign cleared by
    /// `fneg` (0x7fff_ffff_ffff_ffff) for F64.  `bif` overwrites its first
    /// operand, so x moves into the output first -- through v0 when the
    /// output is y's register, which that move would destroy.
    fn emit_scalar_copysign(&mut self, dest: &Option<Value>, args: &[Operand], ty: IrType) {
        let (s0, s1) = if ty == IrType::F32 {
            ("s0", "s1")
        } else {
            ("d0", "d1")
        };
        let x = self.float_operand_reg(&args[0], ty, s0);
        let y = self.float_operand_reg(&args[1], ty, s1);
        let out = self
            .fp_dest_reg(dest, ty)
            .filter(|o| *o == x || *o != y)
            .unwrap_or_else(|| s0.to_string());
        if ty == IrType::F32 {
            self.state.emit("    mvni v2.4s, #0x80, lsl #24");
        } else {
            self.state.emit("    movi v2.2d, #0xffffffffffffffff");
            self.state.emit("    fneg v2.2d, v2.2d");
        }
        if out != x {
            self.state.emit_fmt(format_args!("    fmov {out}, {x}"));
        }
        let vec = |r: &str| format!("v{}", &r[1..]);
        self.state.emit_fmt(format_args!(
            "    bif {}.8b, {}.8b, v2.8b",
            vec(&out),
            vec(&y)
        ));
        if let Some(d) = dest {
            self.store_float_reg(d, ty, &out);
        }
    }

    /// Emit a non-temporal store: load value from args[0], store to dest_ptr.
    fn emit_nontemporal_store(
        &mut self,
        dest_ptr: &Option<Value>,
        args: &[Operand],
        save_reg: &str,
        val_reg: &str,
    ) {
        if let Some(ptr) = dest_ptr {
            self.operand_to_x0(&args[0]);
            self.state
                .emit_fmt(format_args!("    mov {}, {}", save_reg, val_reg));
            self.load_ptr_to_reg(ptr, "x0");
            self.state
                .emit_fmt(format_args!("    str {}, [x0]", save_reg));
        }
    }

    /// Materialize the effective address `args[base_idx] + args[base_idx+1]`
    /// into a register and return its name.
    ///
    /// EVERY register-based Vec* load/store intrinsic carries a (base,
    /// byte-offset) pair — the byte-IV reduction rewrite passes the loop's
    /// marching offset as args[1]. The original ARM lowerings read only
    /// args[0]: the vector loop then loads the SAME lanes every iteration
    /// (sum of 512 i32s returned 512*(a[0]+a[1]) — found via the map-vec
    /// backport's differential test, present in every prior ARM build).
    /// x86's lowering honors the offset; this helper is the ARM equivalent.
    ///
    /// A constant 0 offset keeps the fast path (base register used as-is).
    ///
    /// `size` is the access width in bytes.  A constant offset is encodable
    /// two ways: the scaled unsigned immediate `size * 0..=4095` (`ldr`/`str`)
    /// and the unscaled signed immediate `-256..=255` (`ldur`/`stur` only --
    /// `ldr`/`str` have no unscaled form, so the caller must pick the mnemonic
    /// to match).  The flag returned first is `true` for the unscaled form.
    fn vec_addr_from_args(
        &mut self,
        base: &Operand,
        offset: Option<&Operand>,
        size: i64,
    ) -> (bool, String) {
        let base_phys = self.operand_reg(base).filter(|r| !is_arm_fp_phys(*r));
        let Some(off) = offset.filter(|o| !matches!(o, Operand::Const(c) if c.to_i64() == Some(0)))
        else {
            if let Some(r) = base_phys {
                return (false, callee_saved_name(r).to_string());
            }
            self.operand_to_x0(base);
            self.state.emit("    mov x10, x0");
            return (false, "x10".to_string());
        };
        // Non-zero offset: `[Xn, Xm]`, a scaled immediate `[Xn, #size*k]` or an
        // unscaled one `[Xn, #simm9]` are all single instructions, so no `add
        // x10` staging is needed for them.
        match (
            base_phys,
            self.operand_reg(off).filter(|r| !is_arm_fp_phys(*r)),
        ) {
            (Some(b), Some(o)) => {
                return (
                    false,
                    format!("{}, {}", callee_saved_name(b), callee_saved_name(o)),
                );
            }
            (Some(b), None) => {
                if let Operand::Const(c) = off {
                    let k = c.to_i64().unwrap_or(0);
                    if k > 0 && k % size == 0 && k / size <= 4095 {
                        return (false, format!("{}, #{}", callee_saved_name(b), k));
                    }
                    if (-256..=255).contains(&k) {
                        return (true, format!("{}, #{}", callee_saved_name(b), k));
                    }
                    if (0..=4095).contains(&k) {
                        self.state.emit_fmt(format_args!(
                            "    add x10, {}, #{}",
                            callee_saved_name(b),
                            k
                        ));
                        return (false, "x10".to_string());
                    }
                }
                self.operand_to_x0(off);
                self.state.reg_cache.invalidate_acc();
                return (false, format!("{}, x0", callee_saved_name(b)));
            }
            (None, Some(o)) => {
                self.operand_to_x0(base);
                self.state.emit("    mov x10, x0");
                self.state.reg_cache.invalidate_acc();
                return (false, format!("x10, {}", callee_saved_name(o)));
            }
            (None, None) => {
                // Base not register-resident: build base in x10 first, then
                // form `[x10, x0]` (operand_to_x0 may clobber x0 only — x10 survives).
                self.operand_to_x0(base);
                self.state.emit("    mov x10, x0");
                self.operand_to_x0(off);
                self.state.reg_cache.invalidate_acc();
                return (false, "x10, x0".to_string());
            }
        }
    }

    /// Emit the non-fused two-wide accumulator operation with a hoisted factor.
    /// The addressing and accumulator update are shared by both 128-bit halves.
    fn emit_mul_add_f64x2_hoisted(&mut self, dest_ptr: &Option<Value>, args: &[Operand]) {
        let Some(c_ptr) = dest_ptr else {
            return;
        };
        let b_phys = self.operand_reg(&args[0]).filter(|r| !is_arm_fp_phys(*r));
        let c_phys = self
            .operand_reg(&Operand::Value(*c_ptr))
            .filter(|r| !is_arm_fp_phys(*r));
        let b_addr = b_phys.map(callee_saved_name).unwrap_or("x11");
        let c_addr = c_phys.map(callee_saved_name).unwrap_or("x12");
        if b_phys.is_none() {
            self.operand_to_x0(&args[0]);
            self.state.emit("    mov x11, x0");
        }
        if c_phys.is_none() {
            self.operand_to_x0(&Operand::Value(*c_ptr));
            self.state.emit("    mov x12, x0");
        }
        for disp in ["", ", #16"] {
            self.state
                .emit_fmt(format_args!("    ldr q1, [{}{}]", b_addr, disp));
            self.state
                .emit_fmt(format_args!("    ldr q2, [{}{}]", c_addr, disp));
            self.state.emit("    fmul v3.2d, v1.2d, v15.2d");
            self.state.emit("    fadd v2.2d, v3.2d, v2.2d");
            self.state
                .emit_fmt(format_args!("    str q2, [{}{}]", c_addr, disp));
        }
    }

    pub(super) fn emit_intrinsic_arm(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        match op {
            IntrinsicOp::Lfence | IntrinsicOp::Mfence => {
                self.state.emit("    dmb ish");
            }
            IntrinsicOp::Sfence => {
                self.state.emit("    dmb ishst");
            }
            IntrinsicOp::Pause => {
                self.state.emit("    yield");
            }
            IntrinsicOp::Clflush => {
                // ARM has no direct clflush; use dc civac (clean+invalidate to PoC)
                self.operand_to_x0(&args[0]);
                self.state.emit("    dc civac, x0");
            }
            IntrinsicOp::Prefetch(payload) => {
                // PRFM with GCC's `pftype[write][locality]` table (see
                // `prefetch_prfop`). Dropped only under CCC_NO_PREFETCH.
                if !self.no_prefetch {
                    self.operand_to_x0(&args[0]);
                    self.state
                        .emit_fmt(format_args!("    prfm {}, [x0]", prefetch_prfop(*payload)));
                }
            }
            IntrinsicOp::Movnti => {
                self.emit_nontemporal_store(dest_ptr, args, "w9", "w0");
            }
            IntrinsicOp::Movnti64 => {
                self.emit_nontemporal_store(dest_ptr, args, "x9", "x0");
            }
            IntrinsicOp::Movntdq | IntrinsicOp::Movntpd | IntrinsicOp::Movntps => {
                // Non-temporal 128-bit store: dest_ptr = target, args[0] = source ptr
                if let Some(ptr) = dest_ptr {
                    self.operand_to_x0(&args[0]);
                    self.state.emit("    ldr q0, [x0]");
                    self.load_ptr_to_reg(ptr, "x0");
                    self.state.emit("    str q0, [x0]");
                }
            }
            IntrinsicOp::Loaddqu => {
                // Load 128-bit unaligned: args[0] = source ptr, dest_ptr = result storage
                if let Some(dptr) = dest_ptr {
                    self.operand_to_x0(&args[0]);
                    self.state.emit("    ldr q0, [x0]");
                    self.load_ptr_to_reg(dptr, "x0");
                    self.state.emit("    str q0, [x0]");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Storedqu => {
                // Store 128-bit unaligned: dest_ptr = target ptr, args[0] = source data ptr
                if let Some(ptr) = dest_ptr {
                    self.operand_to_x0(&args[0]);
                    self.state.emit("    ldr q0, [x0]");
                    self.load_ptr_to_reg(ptr, "x0");
                    self.state.emit("    str q0, [x0]");
                }
            }
            IntrinsicOp::Pcmpeqb128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_neon_binary_128(dptr, args, "cmeq");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Pcmpeqd128 => {
                if let Some(dptr) = dest_ptr {
                    // For 32-bit lane equality, load q regs, use cmeq with .4s arrangement
                    self.operand_to_x0(&args[0]);
                    self.state.emit("    ldr q0, [x0]");
                    if let Operand::Value(v) = &args[1] {
                        self.load_ptr_to_reg(v, "x1");
                    } else {
                        self.operand_to_x0(&args[1]);
                        self.state.emit("    mov x1, x0");
                    }
                    self.state.emit("    ldr q1, [x1]");
                    self.state.emit("    cmeq v0.4s, v0.4s, v1.4s");
                    self.load_ptr_to_reg(dptr, "x0");
                    self.state.emit("    str q0, [x0]");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Psubusb128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_neon_binary_128(dptr, args, "uqsub");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Psubsb128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_neon_binary_128(dptr, args, "sqsub");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Por128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_neon_binary_128(dptr, args, "orr");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Pand128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_neon_binary_128(dptr, args, "and");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Pxor128 => {
                if let Some(dptr) = dest_ptr {
                    self.emit_neon_binary_128(dptr, args, "eor");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Pmovmskb128 => {
                // Extract the high bit of each byte in a 128-bit vector into a 16-bit mask.
                // NEON has no pmovmskb equivalent, so we use a multi-step sequence:
                //   1. Load 128-bit data into v0
                //   2. Shift right each byte by 7 to isolate the sign bit
                //   3. Multiply by power-of-2 bit positions, then add across lanes
                self.operand_to_x0(&args[0]);
                self.state.emit("    ldr q0, [x0]");
                self.state.emit("    ushr v0.16b, v0.16b, #7");
                // Load bit position constants: [1,2,4,8,16,32,64,128] repeated
                self.state.emit("    movz x0, #0x0201");
                self.state.emit("    movk x0, #0x0804, lsl #16");
                self.state.emit("    movk x0, #0x2010, lsl #32");
                self.state.emit("    movk x0, #0x8040, lsl #48");
                self.state.emit("    fmov d1, x0");
                self.state.emit("    mov v1.d[1], x0");
                self.state.emit("    mul v0.16b, v0.16b, v1.16b");
                // Split and sum each half
                self.state.emit("    ext v1.16b, v0.16b, v0.16b, #8");
                self.state.emit("    addv b0, v0.8b");
                self.state.emit("    umov w0, v0.b[0]");
                self.state.emit("    addv b1, v1.8b");
                self.state.emit("    umov w1, v1.b[0]");
                self.state.emit("    orr w0, w0, w1, lsl #8");
                self.store_scalar_dest(dest, "x0");
            }
            IntrinsicOp::SetEpi8 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_x0(&args[0]);
                    self.state.emit("    dup v0.16b, w0");
                    self.load_ptr_to_reg(dptr, "x0");
                    self.state.emit("    str q0, [x0]");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::SetEpi32 => {
                if let Some(dptr) = dest_ptr {
                    self.operand_to_x0(&args[0]);
                    self.state.emit("    dup v0.4s, w0");
                    self.load_ptr_to_reg(dptr, "x0");
                    self.state.emit("    str q0, [x0]");
                } else if dest.is_some() {
                    panic!(
                        "arm emit_intrinsic: {op:?} produces a value (dest) but only the dest_ptr form is supported here"
                    );
                }
            }
            IntrinsicOp::Crc32_8
            | IntrinsicOp::Crc32_16
            | IntrinsicOp::Crc32_32
            | IntrinsicOp::Crc32_64 => {
                let is_64 = matches!(op, IntrinsicOp::Crc32_64);
                let (save_reg, crc_inst) = match op {
                    IntrinsicOp::Crc32_8 => ("w9", "crc32cb w9, w9, w0"),
                    IntrinsicOp::Crc32_16 => ("w9", "crc32ch w9, w9, w0"),
                    IntrinsicOp::Crc32_32 => ("w9", "crc32cw w9, w9, w0"),
                    IntrinsicOp::Crc32_64 => ("x9", "crc32cx w9, w9, x0"),
                    _ => unreachable!(),
                };
                self.operand_to_x0(&args[0]);
                self.state.emit_fmt(format_args!(
                    "    mov {}, {}",
                    save_reg,
                    if is_64 { "x0" } else { "w0" }
                ));
                self.operand_to_x0(&args[1]);
                self.state.emit_fmt(format_args!("    {}", crc_inst));
                self.state.emit("    mov x0, x9");
                self.store_scalar_dest(dest, "x0");
            }
            IntrinsicOp::FrameAddress => {
                self.state.emit("    mov x0, x29");
                self.store_scalar_dest(dest, "x0");
            }
            IntrinsicOp::ReturnAddress => {
                // x30 (lr) is clobbered by bl instructions, so read from stack
                self.state.emit("    ldr x0, [x29, #8]");
                self.store_scalar_dest(dest, "x0");
            }
            IntrinsicOp::ThreadPointer => {
                // __builtin_thread_pointer(): read TLS base from tpidr_el0
                self.state.emit("    mrs x0, tpidr_el0");
                self.store_scalar_dest(dest, "x0");
            }
            IntrinsicOp::LoadStackGuard => emit_load_stack_guard_arm(self, dest),
            IntrinsicOp::SqrtF64 => self.emit_f64_unary_neon(dest, args, "fsqrt"),
            IntrinsicOp::SqrtF32 => self.emit_f32_unary_neon(dest, args, "fsqrt"),
            IntrinsicOp::F16ToF32 => {
                self.operand_to_x0(&args[0]);
                self.state.emit("    fmov s0, w0");
                self.state.emit("    fcvt s0, h0");
                if let Some(d) = dest {
                    self.store_float_reg(d, IrType::F32, "s0");
                }
            }
            IntrinsicOp::F32ToF16 => {
                self.float_operand_to_reg(&args[0], IrType::F32, "s0");
                self.state.emit("    fcvt h0, s0");
                self.state.emit("    fmov w0, s0");
                self.state.emit("    and w0, w0, #0xffff");
                self.store_scalar_dest(dest, "x0");
            }
            IntrinsicOp::FabsF64 => self.emit_f64_unary_neon(dest, args, "fabs"),
            IntrinsicOp::FabsF32 => self.emit_f32_unary_neon(dest, args, "fabs"),
            // ── Scalar FP round/FMA/copysign ────────────────────────────────
            // x86 lowered these to SSE ROUNDSD/VFMA/VANDPD; without arms here
            // they hit the silent catch-all and produced uninitialized
            // registers (observed: rint/floor/ceil/trunc/copysign/fma all
            // returned 0.0 on aarch64, vex_move_false_dep outputs DIFFER).
            IntrinsicOp::RoundScalarF64(imm) => {
                // x86 ROUNDSD imm8 rounding modes map 1:1 onto AArch64
                // FRINT* variants; bit 3 (precision mask) is not emitted.
                let frint = match imm & 3 {
                    0 => "frintn", // round to nearest, ties to even
                    1 => "frintm", // toward -inf (floor)
                    2 => "frintp", // toward +inf (ceil)
                    3 => "frintz", // toward zero (trunc)
                    _ => unreachable!("ROUND imm8 mode bits are 2 bits wide"),
                };
                self.emit_f64_unary_neon(dest, args, frint);
            }
            IntrinsicOp::RoundScalarF32(imm) => {
                let frint = match imm & 3 {
                    0 => "frintn",
                    1 => "frintm",
                    2 => "frintp",
                    3 => "frintz",
                    _ => unreachable!("ROUND imm8 mode bits are 2 bits wide"),
                };
                self.emit_f32_unary_neon(dest, args, frint);
            }
            IntrinsicOp::FmaScalarF64 | IntrinsicOp::FmaScalarF32 => {
                // dest = a*b + c, single rounding: one `fmadd` from the
                // operands' registers into the dest's (the signed hook with
                // neither negation).  The fixed-scratch form copied every
                // allocated operand into d0-d2 and the result back out:
                // `fma(a, b, c)` was 7 instructions for Clang's 1.
                if let Some(d) = dest {
                    let ty = if matches!(op, IntrinsicOp::FmaScalarF64) {
                        IrType::F64
                    } else {
                        IrType::F32
                    };
                    self.emit_fused_fma_signed_impl(
                        &args[0], &args[1], &args[2], d, ty, false, false,
                    );
                }
            }
            IntrinsicOp::FmaScalarF64Signed(np, na) | IntrinsicOp::FmaScalarF32Signed(np, na) => {
                // fma(-a, b, -c) & friends after the IR negation peel: the
                // shared signed hook owns the AArch64 family table (note the
                // ISA quirk: `sub` negates the PRODUCT, `n` the ADDEND).
                if let Some(d) = dest {
                    let ty = if matches!(op, IntrinsicOp::FmaScalarF64Signed(..)) {
                        IrType::F64
                    } else {
                        IrType::F32
                    };
                    self.emit_fused_fma_signed_impl(&args[0], &args[1], &args[2], &d, ty, *np, *na);
                }
            }
            IntrinsicOp::CopysignF64 => self.emit_scalar_copysign(dest, args, IrType::F64),
            IntrinsicOp::CopysignF32 => self.emit_scalar_copysign(dest, args, IrType::F32),
            // x86-specific SSE/AES-NI/CLMUL intrinsics - these are x86-only and should
            // not appear in ARM codegen in practice. Cross-compiled code that conditionally
            // uses these behind #ifdef __x86_64__ will have the calls dead-code eliminated.
            // TODO: consider emitting a runtime trap instead of silent zeros
            IntrinsicOp::Aesenc128
            | IntrinsicOp::Aesenclast128
            | IntrinsicOp::Aesdec128
            | IntrinsicOp::Aesdeclast128
            | IntrinsicOp::Aesimc128
            | IntrinsicOp::Aeskeygenassist128
            | IntrinsicOp::Pclmulqdq128
            | IntrinsicOp::Sha1rnds4128
            | IntrinsicOp::Sha1nexte128
            | IntrinsicOp::Sha1msg1128
            | IntrinsicOp::Sha1msg2128
            | IntrinsicOp::Sha256rnds2128
            | IntrinsicOp::Sha256msg1128
            | IntrinsicOp::Sha256msg2128
            | IntrinsicOp::Pslldqi128
            | IntrinsicOp::Psrldqi128
            | IntrinsicOp::Psllqi128
            | IntrinsicOp::Psrlqi128
            | IntrinsicOp::Pshufd128
            | IntrinsicOp::Loadldi128
            | IntrinsicOp::Paddw128
            | IntrinsicOp::Psubw128
            | IntrinsicOp::Pmulhw128
            | IntrinsicOp::Pmaddwd128
            | IntrinsicOp::Pcmpgtw128
            | IntrinsicOp::Pcmpgtb128
            | IntrinsicOp::Psllwi128
            | IntrinsicOp::Psrlwi128
            | IntrinsicOp::Psrawi128
            | IntrinsicOp::Psradi128
            | IntrinsicOp::Pslldi128
            | IntrinsicOp::Psrldi128
            | IntrinsicOp::Paddd128
            | IntrinsicOp::Psubd128
            | IntrinsicOp::Packssdw128
            | IntrinsicOp::Packsswb128
            | IntrinsicOp::Packuswb128
            | IntrinsicOp::Punpcklbw128
            | IntrinsicOp::Punpckhbw128
            | IntrinsicOp::Punpcklwd128
            | IntrinsicOp::Punpckhwd128
            | IntrinsicOp::SetEpi16
            | IntrinsicOp::Pinsrw128
            | IntrinsicOp::Pextrw128
            | IntrinsicOp::Storeldi128
            | IntrinsicOp::Cvtsi128Si32
            | IntrinsicOp::Cvtsi32Si128
            | IntrinsicOp::Cvtsi128Si64
            | IntrinsicOp::Cvtsd2Si64
            | IntrinsicOp::Cvtss2Si64
            | IntrinsicOp::Pshuflw128
            | IntrinsicOp::Pshufhw128
            | IntrinsicOp::Pinsrd128
            | IntrinsicOp::Pextrd128
            | IntrinsicOp::Pinsrb128
            | IntrinsicOp::Pextrb128
            | IntrinsicOp::Pinsrq128
            | IntrinsicOp::Pextrq128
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
                // x86-only intrinsic (AUD-SILENT-ZERO-1).
                //
                // These used to "zero dest if present": 16 bytes of zeros
                // stored ONLY when the destination pointer was a known stack
                // slot.  Any other destination -- a value held in a register,
                // a global, a computed address -- got no store at all and kept
                // its previous contents.  Either way a program that used an
                // x86 intrinsic on an AArch64 target produced a wrong value
                // with no diagnostic anywhere in the pipeline: rc=0 and an
                // all-zero (or stale) "result".
                //
                // Emitting the target's trap instead makes such a program fail
                // loudly at the first EXECUTION of the intrinsic, and leaves
                // the documented cross-compilation idiom intact: code that
                // guards these behind `#ifdef __x86_64__` never reaches this
                // arm, and code that does reach it can no longer compute a
                // value this target has no instruction for.  The destination
                // is deliberately not written: a trap is a terminator, so the
                // following code is unreachable and the register allocator's
                // state after the trap is irrelevant.
                self.emit_unreachable();
            }

            IntrinsicOp::FmaF64x2 => {
                if let Some(c_ptr) = dest_ptr {
                    // Preserve all three addresses before using SIMD registers;
                    // operand_to_x0 may itself need x9 for an indirect value.
                    self.operand_to_x0(&args[0]);
                    self.state.emit("    mov x10, x0");
                    self.operand_to_x0(&args[1]);
                    self.state.emit("    mov x11, x0");
                    self.operand_to_x0(&Operand::Value(*c_ptr));
                    self.state.emit("    mov x12, x0");
                    self.state.emit("    ldr d0, [x10]");
                    self.state.emit("    ldr q1, [x11]");
                    self.state.emit("    ldr q2, [x12]");
                    self.state.emit("    dup v0.2d, v0.d[0]");
                    self.state.emit("    fmla v2.2d, v1.2d, v0.2d");
                    self.state.emit("    str q2, [x12]");
                }
            }

            IntrinsicOp::BroadcastLoadF64 => {
                self.operand_to_x0(&args[0]);
                self.state.emit("    ldr d15, [x0]");
                self.state.emit("    dup v15.2d, v15.d[0]");
            }

            IntrinsicOp::FmaF64x2Hoisted => {
                if let Some(c_ptr) = dest_ptr {
                    let b_phys = self.operand_reg(&args[0]).filter(|r| !is_arm_fp_phys(*r));
                    let c_phys = self
                        .operand_reg(&Operand::Value(*c_ptr))
                        .filter(|r| !is_arm_fp_phys(*r));
                    let b_addr = b_phys.map(callee_saved_name).unwrap_or("x11");
                    let c_addr = c_phys.map(callee_saved_name).unwrap_or("x12");
                    if b_phys.is_none() {
                        self.operand_to_x0(&args[0]);
                        self.state.emit("    mov x11, x0");
                    }
                    if c_phys.is_none() {
                        self.operand_to_x0(&Operand::Value(*c_ptr));
                        self.state.emit("    mov x12, x0");
                    }
                    self.state
                        .emit_fmt(format_args!("    ldr q1, [{}]", b_addr));
                    self.state
                        .emit_fmt(format_args!("    ldr q2, [{}]", c_addr));
                    self.state.emit("    fmla v2.2d, v1.2d, v15.2d");
                    self.state
                        .emit_fmt(format_args!("    str q2, [{}]", c_addr));
                    self.state
                        .emit_fmt(format_args!("    ldr q1, [{}, #16]", b_addr));
                    self.state
                        .emit_fmt(format_args!("    ldr q2, [{}, #16]", c_addr));
                    self.state.emit("    fmla v2.2d, v1.2d, v15.2d");
                    self.state
                        .emit_fmt(format_args!("    str q2, [{}, #16]", c_addr));
                }
            }

            IntrinsicOp::MulAddF64x2Hoisted => {
                // This arm keeps the non-contracted operation total; the
                // AArch64 vectorizer currently emits the fused form.
                self.emit_mul_add_f64x2_hoisted(dest_ptr, args);
            }

            IntrinsicOp::VecZeroI64x2 => {
                if let Some(d) = dest {
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        self.state.vector_values.insert(d.0);
                        self.state
                            .emit_fmt(format_args!("    eor {0}.16b, {0}.16b, {0}.16b", name));
                    } else {
                        self.state.emit("    eor v0.16b, v0.16b, v0.16b");
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            IntrinsicOp::VecLoadWidenI32ToI64x2 => {
                if let Some(d) = dest {
                    let (unscaled, addr) = self.vec_addr_from_args(&args[0], args.get(1), 8);
                    let mnem = if unscaled { "ldur" } else { "ldr" };
                    self.state.emit_fmt(format_args!("    {mnem} d0, [{addr}]"));
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        self.state.vector_values.insert(d.0);
                        self.state
                            .emit_fmt(format_args!("    sxtl {}.2d, v0.2s", name));
                    } else {
                        self.state.emit("    sxtl v0.2d, v0.2s");
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            IntrinsicOp::VecAddI64x2 | IntrinsicOp::VecMulI64x2 => {
                if let Some(d) = dest {
                    let a = self.load_vector_value_128(&args[0], "q0");
                    let b = self.load_vector_value_128(&args[1], "q1");
                    if *op == IntrinsicOp::VecAddI64x2 {
                        if let Some(name) = self.assigned_vector_reg(d.0) {
                            self.state.vector_values.insert(d.0);
                            self.state
                                .emit_fmt(format_args!("    add {}.2d, {}.2d, {}.2d", name, a, b));
                        } else {
                            self.state
                                .emit_fmt(format_args!("    add v0.2d, {}.2d, {}.2d", a, b));
                            self.store_vector_value_128(d, "q0");
                        }
                    } else {
                        // NEON has no 64-bit integer MUL (armasm rejects
                        // `mul v.2d`). Expand per 64-bit lane into GPRs:
                        // wrapping i64 multiply is exactly `mul x, x, x`.
                        // Scratch is confined to x0/x9; q0 (a) and q1 (b)
                        // stay intact until each lane's product is written.
                        let lane = |rd: &str, idx: u32| -> String {
                            format!("    mov {}.d[{}], x0", rd, idx)
                        };
                        let compute = |idx: u32| -> [String; 3] {
                            [
                                format!("    umov x0, {}.d[{}]", a, idx),
                                format!("    umov x9, {}.d[{}]", b, idx),
                                "    mul x0, x0, x9".to_string(),
                            ]
                        };
                        if let Some(name) = self.assigned_vector_reg(d.0) {
                            self.state.vector_values.insert(d.0);
                            for ins in compute(0) {
                                self.state.emit(&ins);
                            }
                            self.state.emit(lane(&name, 0).as_str());
                            for ins in compute(1) {
                                self.state.emit(&ins);
                            }
                            self.state.emit(lane(&name, 1).as_str());
                        } else {
                            for ins in compute(0) {
                                self.state.emit(&ins);
                            }
                            self.state.emit(lane("v0", 0).as_str());
                            for ins in compute(1) {
                                self.state.emit(&ins);
                            }
                            self.state.emit(lane("v0", 1).as_str());
                            self.store_vector_value_128(d, "q0");
                        }
                    }
                }
            }

            IntrinsicOp::VecHorizontalAddI64x2 => {
                let a = self.load_vector_value_128(&args[0], "q0");
                self.state.emit_fmt(format_args!("    addp d0, {}.2d", a));
                self.state.emit("    fmov x0, d0");
                if let Some(d) = dest {
                    self.store_x0_to(d);
                }
            }

            // NEON smaxv: horizontal signed max of 4 I32 lanes into a scalar.
            // The result is a full-width I32 (smaxv writes s0's low 32 bits);
            // fmov w0 zero-extends into x0, matching the I32 store contract.
            IntrinsicOp::VecHorizontalMaxI32x4 => {
                let a = self.load_vector_value_128(&args[0], "q0");
                self.state.emit_fmt(format_args!("    smaxv s0, {}.4s", a));
                self.state.emit("    fmov w0, s0");
                if let Some(d) = dest {
                    self.store_x0_to(d);
                }
            }

            // NEON sadalp: accumulate sign-extended adjacent pairs of a 4×I32
            // vector into a 2×I64 accumulator (one instruction per 4 elements).
            IntrinsicOp::VecSadalpI32x4 => {
                if let Some(d) = dest {
                    let acc = self.load_vector_value_128(&args[0], "q0");
                    let src = self.load_vector_value_128(&args[1], "q1");
                    self.emit_neon_accumulate(d, &acc, &[&src], None, |home| {
                        format!("    sadalp {home}.2d, {src}.4s")
                    });
                }
            }

            // NEON smlal/smlal2: accumulate sign-extended products of the low
            // (2s) or high (4s) halves of two 4×I32 vectors into a 2×I64 acc.
            IntrinsicOp::VecSmlalLoI32x4 | IntrinsicOp::VecSmlalHiI32x4 => {
                if let Some(d) = dest {
                    let acc = self.load_vector_value_128(&args[0], "q0");
                    let a = self.load_vector_value_128(&args[1], "q1");
                    let b = self.load_vector_value_128(&args[2], "q2");
                    let (mnemonic, suffix) = if *op == IntrinsicOp::VecSmlalLoI32x4 {
                        ("smlal", "2s")
                    } else {
                        ("smlal2", "4s")
                    };
                    self.emit_neon_accumulate(d, &acc, &[&a, &b], None, |home| {
                        format!("    {mnemonic} {home}.2d, {a}.{suffix}, {b}.{suffix}")
                    });
                }
            }

            IntrinsicOp::VecLoadWidenU16ToI32x4 | IntrinsicOp::VecLoadWidenI16ToI32x4 => {
                assert!(
                    (2..=3).contains(&args.len()),
                    "halfword widening load arguments"
                );
                if let Some(d) = dest {
                    // Keep exact 8-byte address scaling, not Q-load scaling.
                    // A later address fold may add a constant displacement.
                    let disp = if args.len() == 3 {
                        checked_vec_control(
                            args.get(2),
                            i64::MIN..=i64::MAX,
                            "widening load displacement",
                        )
                    } else {
                        0
                    };
                    let offset = if matches!(&args[1], Operand::Const(_)) {
                        Some(checked_vec_control(
                            args.get(1),
                            i64::MIN..=i64::MAX,
                            "widening load offset",
                        ))
                    } else {
                        None
                    };
                    let (unscaled, addr) = if disp == 0 {
                        self.vec_addr_from_args(&args[0], args.get(1), 8)
                    } else if let Some(offset) = offset {
                        let combined = Operand::Const(crate::ir::reexports::IrConst::I64(
                            offset.wrapping_add(disp),
                        ));
                        self.vec_addr_from_args(&args[0], Some(&combined), 8)
                    } else {
                        self.operand_to_x0(&args[0]);
                        self.state.emit("    mov x10, x0");
                        self.operand_to_x0(&args[1]);
                        self.state.emit("    add x0, x10, x0");
                        self.emit_add_imm_to_acc(disp);
                        self.state.reg_cache.invalidate_acc();
                        (false, "x0".to_string())
                    };
                    let load = if unscaled { "ldur" } else { "ldr" };
                    let home = self.assigned_vector_reg(d.0);
                    let out = home.as_deref().unwrap_or("v0");
                    let dreg = out.replacen('v', "d", 1);
                    let widen = if *op == IntrinsicOp::VecLoadWidenI16ToI32x4 {
                        "sshll"
                    } else {
                        "ushll"
                    };
                    self.state
                        .emit_fmt(format_args!("    {load} {dreg}, [{addr}]"));
                    self.state
                        .emit_fmt(format_args!("    {widen} {out}.4s, {out}.4h, #0"));
                    if home.is_some() {
                        self.state.vector_values.insert(d.0);
                    } else {
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            // Register-based vector operations (NEON 128-bit).
            // All 128-bit lane widths share the full Q-register load/zero/store.
            IntrinsicOp::VecLoadI8x16
            | IntrinsicOp::VecLoadI16x8
            | IntrinsicOp::VecLoadF64x2
            | IntrinsicOp::VecLoadF32x4
            | IntrinsicOp::VecLoadI32x4
            | IntrinsicOp::VecLoadI64x2 => {
                if let Some(d) = dest {
                    let (unscaled, addr) = self.vec_addr_from_args(&args[0], args.get(1), 16);
                    let mnem = if unscaled { "ldur" } else { "ldr" };
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        // Load directly into the assigned register (no copy).
                        self.state.vector_values.insert(d.0);
                        let qname = name.replacen('v', "q", 1);
                        self.state
                            .emit_fmt(format_args!("    {mnem} {}, [{addr}]", qname));
                    } else {
                        self.state.emit_fmt(format_args!("    {mnem} q0, [{addr}]"));
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            IntrinsicOp::VecZeroF64x2 | IntrinsicOp::VecZeroF32x4 | IntrinsicOp::VecZeroI32x4 => {
                if let Some(d) = dest {
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        self.state.vector_values.insert(d.0);
                        self.state
                            .emit_fmt(format_args!("    eor {0}.16b, {0}.16b, {0}.16b", name));
                    } else {
                        self.state.emit("    eor v0.16b, v0.16b, v0.16b");
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            op if self.try_emit_neon128_binop_or_minmax(dest, op, args) => {}
            op if self.try_emit_neon128_cmp_or_blend(dest, op, args) => {}
            op if self.try_emit_neon128_shift_or_lane(dest, op, args) => {}

            // Packed fused multiply-add, args = [a, b, acc] (see
            // `IntrinsicOp::VecFmaF64x2`): NEON's accumulating `fmla`/`fmls`
            // (Vd +/-= Vn*Vm, one rounding) for the `acc +/- a*b` forms; the
            // `a*b - acc` and `-a*b - acc` forms negate the accumulator
            // first, which is exact, so they keep the single rounding and
            // the sign of a zero result (negating the fused result instead
            // would turn `0*x - 0 = +0` into -0).
            IntrinsicOp::VecFmaF64x2
            | IntrinsicOp::VecFnmaF64x2
            | IntrinsicOp::VecFmsF64x2
            | IntrinsicOp::VecFnmsF64x2
            | IntrinsicOp::VecFmaF32x4
            | IntrinsicOp::VecFnmaF32x4
            | IntrinsicOp::VecFmsF32x4
            | IntrinsicOp::VecFnmsF32x4 => {
                if let Some(d) = dest {
                    self.emit_neon_fused_multiply_add(d, op, args);
                }
            }

            IntrinsicOp::VecBroadcastF64x2 | IntrinsicOp::VecBroadcastF32x4 => {
                if let Some(d) = dest {
                    let (ty, lane, suffix) = if matches!(op, IntrinsicOp::VecBroadcastF64x2) {
                        (IrType::F64, "d", "2d")
                    } else {
                        (IrType::F32, "s", "4s")
                    };
                    self.float_operand_to_reg(
                        &args[0],
                        ty,
                        if ty == IrType::F64 { "d0" } else { "s0" },
                    );
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        self.state.vector_values.insert(d.0);
                        self.state
                            .emit_fmt(format_args!("    dup {}.{}, v0.{}[0]", name, suffix, lane));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    dup v0.{}, v0.{}[0]", suffix, lane));
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            IntrinsicOp::VecBroadcastI8x16
            | IntrinsicOp::VecBroadcastI16x8
            | IntrinsicOp::VecBroadcastI32x4 => {
                if let Some(d) = dest {
                    let suffix = match op {
                        IntrinsicOp::VecBroadcastI8x16 => "16b",
                        IntrinsicOp::VecBroadcastI16x8 => "8h",
                        _ => "4s",
                    };
                    self.operand_to_x0(&args[0]);
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        self.state.vector_values.insert(d.0);
                        self.state
                            .emit_fmt(format_args!("    dup {}.{suffix}, w0", name));
                    } else {
                        self.state.emit_fmt(format_args!("    dup v0.{suffix}, w0"));
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            IntrinsicOp::VecBroadcastI64x2 => {
                if let Some(d) = dest {
                    self.operand_to_x0(&args[0]);
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        self.state.vector_values.insert(d.0);
                        self.state.emit_fmt(format_args!("    dup {}.2d, x0", name));
                    } else {
                        self.state.emit("    dup v0.2d, x0");
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            IntrinsicOp::VecSqrtF64x2
            | IntrinsicOp::VecSqrtF32x4
            | IntrinsicOp::VecRoundF64x2
            | IntrinsicOp::VecRoundF32x4 => {
                if let (Some(d), Some(src)) = (dest, args.first()) {
                    let mnem =
                        if matches!(op, IntrinsicOp::VecSqrtF64x2 | IntrinsicOp::VecSqrtF32x4) {
                            "fsqrt"
                        } else {
                            let imm = args
                                .iter()
                                .rev()
                                .find_map(|a| match a {
                                    Operand::Const(c) => c.to_i64(),
                                    _ => None,
                                })
                                .unwrap_or(0);
                            ["frintn", "frintm", "frintp", "frintz"][(imm as usize) & 3]
                        };
                    let a = self.load_vector_value_128(src, "q0");
                    let suffix =
                        if matches!(op, IntrinsicOp::VecSqrtF64x2 | IntrinsicOp::VecRoundF64x2) {
                            "2d"
                        } else {
                            "4s"
                        };
                    if let Some(name) = self.assigned_vector_reg(d.0) {
                        self.state.vector_values.insert(d.0);
                        self.state.emit_fmt(format_args!(
                            "    {} {}.{}, {}.{}",
                            mnem, name, suffix, a, suffix
                        ));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} v0.{}, {}.{}", mnem, suffix, a, suffix));
                        self.store_vector_value_128(d, "q0");
                    }
                }
            }

            IntrinsicOp::VecStoreI8x16
            | IntrinsicOp::VecStoreI16x8
            | IntrinsicOp::VecStoreF64x2
            | IntrinsicOp::VecStoreF32x4
            | IntrinsicOp::VecStoreI32x4
            | IntrinsicOp::VecStoreI64x2 => {
                // Store one 128-bit vector to dest_ptr.
                if let &Some(ptr) = dest_ptr {
                    let src = self.load_vector_value_128(&args[0], "q0");
                    let (unscaled, addr) = if args.len() >= 3 {
                        self.vec_addr_from_args(&args[1], args.get(2), 16)
                    } else {
                        let base_phys = self
                            .operand_reg(&Operand::Value(ptr))
                            .filter(|r| !is_arm_fp_phys(*r));
                        if let Some(reg) = base_phys {
                            (false, callee_saved_name(reg).to_string())
                        } else {
                            self.operand_to_x0(&Operand::Value(ptr));
                            (false, "x0".to_string())
                        }
                    };
                    let mnem = if unscaled { "stur" } else { "str" };
                    self.state.emit_fmt(format_args!(
                        "    {mnem} {}, [{addr}]",
                        src.replacen('v', "q", 1)
                    ));
                }
            }

            IntrinsicOp::VecHorizontalAddF64x2 => {
                let a = self.load_vector_value_128(&args[0], "q0");
                self.state.emit_fmt(format_args!("    faddp d0, {}.2d", a));
                if let Some(d) = dest {
                    self.store_float_reg(d, IrType::F64, "d0");
                }
            }

            IntrinsicOp::VecHorizontalAddI32x4 => {
                let a = self.load_vector_value_128(&args[0], "q0");
                self.state.emit_fmt(format_args!("    addv s0, {}.4s", a));
                self.state.emit("    fmov w0, s0");
                if let Some(d) = dest {
                    self.store_x0_to(d);
                }
            }
            IntrinsicOp::VecHorizontalAddF32x4 => {
                let a = self.load_vector_value_128(&args[0], "q0");
                self.state.emit_fmt(format_args!("    addv s0, {}.4s", a));
                if let Some(d) = dest {
                    self.store_float_reg(d, IrType::F32, "s0");
                }
            }

            // Long-double / _Float128 sign-bit intrinsics. AArch64 long
            // double is IEEE binary128: sign bit 127 = bit 63 of the HIGH
            // qword (unlike x87 80-bit, where x86 patches byte 9). Pure GPR
            // bit ops on the slot-homed 16 bytes — no soft-float call, no
            // rounding of the quiet-bit payload, NaN sign preserved.
            IntrinsicOp::LDFabs | IntrinsicOp::F128Fabs => {
                if let Some(d) = dest {
                    self.emit_f128_operand_to_q0_full(&args[0]);
                    self.state.emit("    mov x0, v0.d[0]");
                    self.state.emit("    mov x9, v0.d[1]");
                    self.state.emit("    movz x10, #0x8000, lsl #48");
                    self.state.emit("    bic x9, x9, x10");
                    self.state.emit("    fmov d0, x0");
                    self.state.emit("    mov v0.d[1], x9");
                    if let Some(slot) = self.state.get_slot(d.0) {
                        self.emit_f128_store_q0_to_slot(slot);
                        // The dest slot now holds full-precision f128; mark
                        // it so later loads take the 16-byte path instead of
                        // the f64-extend fallback (wrong for copysign/fabs).
                        self.state.track_f128_self(d.0);
                    } else {
                        // Invariant: on AArch64 every f128 value lives in a
                        // stack slot -- `track_f128_self` registers a value the
                        // f128 readers resolve through `f128_resolve_slot_addr`,
                        // so a register home would be invisible to its own
                        // consumers.  The register allocator has never produced
                        // one here (checked across -O0..-O3 on the f128
                        // intrinsic corpus), so this is unreachable today; if
                        // that ever changes, trap rather than leave the
                        // destination uninitialised.
                        self.emit_unreachable();
                    }
                }
            }
            IntrinsicOp::F128Neg => {
                if let Some(d) = dest {
                    self.emit_f128_operand_to_q0_full(&args[0]);
                    self.state.emit("    mov x0, v0.d[0]");
                    self.state.emit("    mov x9, v0.d[1]");
                    self.state.emit("    movz x10, #0x8000, lsl #48");
                    self.state.emit("    eor x9, x9, x10");
                    self.state.emit("    fmov d0, x0");
                    self.state.emit("    mov v0.d[1], x9");
                    if let Some(slot) = self.state.get_slot(d.0) {
                        self.emit_f128_store_q0_to_slot(slot);
                        self.state.track_f128_self(d.0);
                    } else {
                        // Invariant: on AArch64 every f128 value lives in a
                        // stack slot -- `track_f128_self` registers a value the
                        // f128 readers resolve through `f128_resolve_slot_addr`,
                        // so a register home would be invisible to its own
                        // consumers.  The register allocator has never produced
                        // one here (checked across -O0..-O3 on the f128
                        // intrinsic corpus), so this is unreachable today; if
                        // that ever changes, trap rather than leave the
                        // destination uninitialised.
                        self.emit_unreachable();
                    }
                }
            }
            IntrinsicOp::LDCopysign | IntrinsicOp::F128Copysign => {
                // copysign(x, y): result = {x.lo, (x.hi & ~SIGN) | (y.hi & SIGN)}.
                if let Some(d) = dest {
                    self.emit_f128_operand_to_q0_full(&args[0]);
                    self.state.emit("    mov x0, v0.d[0]");
                    self.state.emit("    mov x1, v0.d[1]");
                    self.emit_f128_operand_to_q0_full(&args[1]);
                    self.state.emit("    mov x9, v0.d[1]");
                    self.state.emit("    movz x10, #0x8000, lsl #48");
                    self.state.emit("    and x9, x9, x10");
                    self.state.emit("    mvn x10, x10");
                    self.state.emit("    and x1, x1, x10");
                    self.state.emit("    orr x1, x1, x9");
                    self.state.emit("    fmov d0, x0");
                    self.state.emit("    mov v0.d[1], x1");
                    if let Some(slot) = self.state.get_slot(d.0) {
                        self.emit_f128_store_q0_to_slot(slot);
                        self.state.track_f128_self(d.0);
                    } else {
                        // Invariant: on AArch64 every f128 value lives in a
                        // stack slot -- `track_f128_self` registers a value the
                        // f128 readers resolve through `f128_resolve_slot_addr`,
                        // so a register home would be invisible to its own
                        // consumers.  The register allocator has never produced
                        // one here (checked across -O0..-O3 on the f128
                        // intrinsic corpus), so this is unreachable today; if
                        // that ever changes, trap rather than leave the
                        // destination uninitialised.
                        self.emit_unreachable();
                    }
                }
            }

            _ if unsupported_arm_vector_intrinsic(op) => self.emit_unreachable(),
            // The former `_ => no-op` silently discarded every other
            // unhandled computation (e.g. Psubusw128, which NEON could lower
            // with `uqsub .8h`), leaving its result register uninitialized.
            // This is the same contract as `unsupported_arm_vector_intrinsic`
            // one arm above: a computation that reaches the backend without a
            // lowering traps at runtime instead of corrupting silently.
            unhandled => {
                let _ = unhandled;
                self.emit_unreachable()
            }
        }
    }

    fn try_emit_neon128_binop_or_minmax(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> bool {
        if matches!(
            op,
            IntrinsicOp::VecMinF32x4
                | IntrinsicOp::VecMaxF32x4
                | IntrinsicOp::VecMinF64x2
                | IntrinsicOp::VecMaxF64x2
        ) {
            if let Some(d) = dest {
                let a = self.load_vector_value_128(&args[0], "q0");
                let b = self.load_vector_value_128(&args[1], "q1");
                let suffix = if matches!(op, IntrinsicOp::VecMinF64x2 | IntrinsicOp::VecMaxF64x2) {
                    "2d"
                } else {
                    "4s"
                };
                let direct = self.assigned_vector_reg(d.0).filter(|r| r != &a && r != &b);
                let out = direct.as_deref().unwrap_or("v2");
                if matches!(op, IntrinsicOp::VecMaxF32x4 | IntrinsicOp::VecMaxF64x2) {
                    self.state.emit_fmt(format_args!(
                        "    fcmgt {out}.{suffix}, {a}.{suffix}, {b}.{suffix}"
                    ));
                } else {
                    self.state.emit_fmt(format_args!(
                        "    fcmgt {out}.{suffix}, {b}.{suffix}, {a}.{suffix}"
                    ));
                }
                self.state
                    .emit_fmt(format_args!("    bsl {out}.16b, {a}.16b, {b}.16b"));
                if direct.is_some() {
                    self.state.vector_values.insert(d.0);
                } else {
                    self.store_vector_value_128(d, "q2");
                }
            }
            return true;
        }
        let Some((mnemonic, suffix)) = (match op {
            IntrinsicOp::VecAddF64x2 => Some(("fadd", "2d")),
            IntrinsicOp::VecMulF64x2 => Some(("fmul", "2d")),
            IntrinsicOp::VecSubF64x2 => Some(("fsub", "2d")),
            IntrinsicOp::VecDivF64x2 => Some(("fdiv", "2d")),
            IntrinsicOp::VecAddF32x4 => Some(("fadd", "4s")),
            IntrinsicOp::VecMulF32x4 => Some(("fmul", "4s")),
            IntrinsicOp::VecSubF32x4 => Some(("fsub", "4s")),
            IntrinsicOp::VecDivF32x4 => Some(("fdiv", "4s")),
            IntrinsicOp::VecAddI8x16 => Some(("add", "16b")),
            IntrinsicOp::VecAddI16x8 => Some(("add", "8h")),
            IntrinsicOp::VecAddI32x4 => Some(("add", "4s")),
            IntrinsicOp::VecSubI8x16 => Some(("sub", "16b")),
            IntrinsicOp::VecSubI16x8 => Some(("sub", "8h")),
            IntrinsicOp::VecSubI32x4 => Some(("sub", "4s")),
            IntrinsicOp::VecSubI64x2 => Some(("sub", "2d")),
            IntrinsicOp::VecMulI16x8 => Some(("mul", "8h")),
            IntrinsicOp::VecMulI32x4 => Some(("mul", "4s")),
            IntrinsicOp::VecSubSatU16x8 => Some(("uqsub", "8h")),
            IntrinsicOp::VecAndI8x16
            | IntrinsicOp::VecAndI16x8
            | IntrinsicOp::VecAndI32x4
            | IntrinsicOp::VecAndI64x2 => Some(("and", "16b")),
            IntrinsicOp::VecOrI8x16
            | IntrinsicOp::VecOrI16x8
            | IntrinsicOp::VecOrI32x4
            | IntrinsicOp::VecOrI64x2 => Some(("orr", "16b")),
            IntrinsicOp::VecXorI8x16
            | IntrinsicOp::VecXorI16x8
            | IntrinsicOp::VecXorI32x4
            | IntrinsicOp::VecXorI64x2
            | IntrinsicOp::VecXorF32x4
            | IntrinsicOp::VecXorF64x2 => Some(("eor", "16b")),
            IntrinsicOp::VecMinU8x16 => Some(("umin", "16b")),
            IntrinsicOp::VecMaxU8x16 => Some(("umax", "16b")),
            IntrinsicOp::VecMinI8x16 => Some(("smin", "16b")),
            IntrinsicOp::VecMaxI8x16 => Some(("smax", "16b")),
            IntrinsicOp::VecMinI16x8 => Some(("smin", "8h")),
            IntrinsicOp::VecMaxI16x8 => Some(("smax", "8h")),
            IntrinsicOp::VecMinU16x8 => Some(("umin", "8h")),
            IntrinsicOp::VecMaxU16x8 => Some(("umax", "8h")),
            IntrinsicOp::VecSmaxI32x4 => Some(("smax", "4s")),
            IntrinsicOp::VecSminI32x4 => Some(("smin", "4s")),
            IntrinsicOp::VecMinU32x4 => Some(("umin", "4s")),
            IntrinsicOp::VecMaxU32x4 => Some(("umax", "4s")),
            _ => None,
        }) else {
            return false;
        };
        if let Some(d) = dest {
            let a = self.load_vector_value_128(&args[0], "q0");
            let b = self.load_vector_value_128(&args[1], "q1");
            if let Some(name) = self.assigned_vector_reg(d.0) {
                self.state.vector_values.insert(d.0);
                self.state.emit_fmt(format_args!(
                    "    {} {}.{}, {}.{}, {}.{}",
                    mnemonic, name, suffix, a, suffix, b, suffix
                ));
            } else {
                self.state.emit_fmt(format_args!(
                    "    {} v0.{}, {}.{}, {}.{}",
                    mnemonic, suffix, a, suffix, b, suffix
                ));
                self.store_vector_value_128(d, "q0");
            }
        }
        true
    }

    fn try_emit_neon128_cmp_or_blend(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> bool {
        if let Some(suffix) = match op {
            IntrinsicOp::VecCmpI8x16 => Some("16b"),
            IntrinsicOp::VecCmpI16x8 => Some("8h"),
            IntrinsicOp::VecCmpI32x4 => Some("4s"),
            IntrinsicOp::VecCmpI64x2 => Some("2d"),
            _ => None,
        } {
            if let Some(d) = dest {
                let a = self.load_vector_value_128(&args[0], "q0");
                let b = self.load_vector_value_128(&args[1], "q1");
                let pred = match args.get(2) {
                    Some(Operand::Const(c)) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                let out = self
                    .assigned_vector_reg(d.0)
                    .unwrap_or_else(|| "v0".to_string());
                match pred {
                    0 => self.state.emit_fmt(format_args!(
                        "    cmeq {out}.{suffix}, {a}.{suffix}, {b}.{suffix}"
                    )),
                    1 => self.state.emit_fmt(format_args!(
                        "    cmgt {out}.{suffix}, {b}.{suffix}, {a}.{suffix}"
                    )),
                    2 => self.state.emit_fmt(format_args!(
                        "    cmge {out}.{suffix}, {b}.{suffix}, {a}.{suffix}"
                    )),
                    4 => {
                        self.state.emit_fmt(format_args!(
                            "    cmeq {out}.{suffix}, {a}.{suffix}, {b}.{suffix}"
                        ));
                        self.state
                            .emit_fmt(format_args!("    mvn {out}.16b, {out}.16b"));
                    }
                    5 => self.state.emit_fmt(format_args!(
                        "    cmhi {out}.{suffix}, {b}.{suffix}, {a}.{suffix}"
                    )),
                    6 => self.state.emit_fmt(format_args!(
                        "    cmhs {out}.{suffix}, {b}.{suffix}, {a}.{suffix}"
                    )),
                    _ => self.emit_unreachable(),
                }
                if self.assigned_vector_reg(d.0).is_some() {
                    self.state.vector_values.insert(d.0);
                } else {
                    self.store_vector_value_128(d, "q0");
                }
            }
            return true;
        }
        if matches!(op, IntrinsicOp::VecCmpF32x4 | IntrinsicOp::VecCmpF64x2) {
            if let Some(d) = dest {
                let a = self.load_vector_value_128(&args[0], "q0");
                let b = self.load_vector_value_128(&args[1], "q1");
                let pred = match args.get(2) {
                    Some(Operand::Const(c)) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                let suffix = if *op == IntrinsicOp::VecCmpF64x2 {
                    "2d"
                } else {
                    "4s"
                };
                let out = self
                    .assigned_vector_reg(d.0)
                    .unwrap_or_else(|| "v0".to_string());
                match pred {
                    0 => self.state.emit_fmt(format_args!(
                        "    fcmeq {out}.{suffix}, {a}.{suffix}, {b}.{suffix}"
                    )),
                    1 => self.state.emit_fmt(format_args!(
                        "    fcmgt {out}.{suffix}, {b}.{suffix}, {a}.{suffix}"
                    )),
                    2 => self.state.emit_fmt(format_args!(
                        "    fcmge {out}.{suffix}, {b}.{suffix}, {a}.{suffix}"
                    )),
                    4 | 5 | 6 => {
                        let (cm, lhs, rhs) = match pred {
                            4 => ("fcmeq", &a, &b),
                            5 => ("fcmgt", &b, &a),
                            _ => ("fcmge", &b, &a),
                        };
                        self.state.emit_fmt(format_args!(
                            "    {cm} {out}.{suffix}, {lhs}.{suffix}, {rhs}.{suffix}"
                        ));
                        self.state
                            .emit_fmt(format_args!("    mvn {out}.16b, {out}.16b"));
                    }
                    _ => self.emit_unreachable(),
                }
                if self.assigned_vector_reg(d.0).is_some() {
                    self.state.vector_values.insert(d.0);
                } else {
                    self.store_vector_value_128(d, "q0");
                }
            }
            return true;
        }
        let Some((suffix, shift)) = (match op {
            IntrinsicOp::VecBlendvI8x16 | IntrinsicOp::VecBlendvI16x8 => Some(("16b", 7)),
            IntrinsicOp::VecBlendvI32x4 | IntrinsicOp::VecBlendvF32x4 => Some(("4s", 31)),
            IntrinsicOp::VecBlendvF64x2 => Some(("2d", 63)),
            _ => None,
        }) else {
            return false;
        };
        if let Some(d) = dest {
            let f_val = self.load_vector_value_128(&args[0], "q0");
            let t_val = self.load_vector_value_128(&args[1], "q1");
            let mask = self.load_vector_value_128(&args[2], "q2");
            let direct = self
                .assigned_vector_reg(d.0)
                .filter(|r| r != &f_val && r != &t_val);
            let out = direct.as_deref().unwrap_or("v2");
            self.state.emit_fmt(format_args!(
                "    sshr {out}.{suffix}, {mask}.{suffix}, #{shift}"
            ));
            self.state
                .emit_fmt(format_args!("    bsl {out}.16b, {t_val}.16b, {f_val}.16b"));
            if direct.is_some() {
                self.state.vector_values.insert(d.0);
            } else {
                self.store_vector_value_128(d, "q2");
            }
        }
        true
    }

    fn try_emit_neon128_shift_or_lane(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> bool {
        if let Some((mnem, suffix, lane_bits)) = match op {
            IntrinsicOp::VecShlI16x8 => Some(("shl", "8h", 16)),
            IntrinsicOp::VecShlI32x4 => Some(("shl", "4s", 32)),
            IntrinsicOp::VecShlI64x2 => Some(("shl", "2d", 64)),
            IntrinsicOp::VecLShrI16x8 => Some(("ushr", "8h", 16)),
            IntrinsicOp::VecLShrI32x4 => Some(("ushr", "4s", 32)),
            IntrinsicOp::VecLShrI64x2 => Some(("ushr", "2d", 64)),
            IntrinsicOp::VecAShrI16x8 => Some(("sshr", "8h", 16)),
            IntrinsicOp::VecAShrI32x4 => Some(("sshr", "4s", 32)),
            _ => None,
        } {
            if let Some(d) = dest {
                let a = self.load_vector_value_128(&args[0], "q0");
                let shift = match args.get(1) {
                    Some(Operand::Const(c)) => c.to_i64().unwrap_or(0),
                    _ => 0,
                };
                let out = self
                    .assigned_vector_reg(d.0)
                    .unwrap_or_else(|| "v0".to_string());
                if shift <= 0 {
                    if out != a {
                        self.state
                            .emit_fmt(format_args!("    mov {out}.16b, {a}.16b"));
                    }
                } else if shift >= lane_bits {
                    if mnem == "sshr" {
                        let max_s = lane_bits - 1;
                        self.state.emit_fmt(format_args!(
                            "    sshr {out}.{suffix}, {a}.{suffix}, #{max_s}"
                        ));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    eor {out}.16b, {out}.16b, {out}.16b"));
                    }
                } else {
                    self.state.emit_fmt(format_args!(
                        "    {mnem} {out}.{suffix}, {a}.{suffix}, #{shift}"
                    ));
                }
                if self.assigned_vector_reg(d.0).is_some() {
                    self.state.vector_values.insert(d.0);
                } else {
                    self.store_vector_value_128(d, "q0");
                }
            }
            return true;
        }
        match op {
            IntrinsicOp::VecSadbwU8x16 => {
                if let Some(d) = dest {
                    let a = self.load_vector_value_128(&args[0], "q0");
                    let b = self.load_vector_value_128(&args[1], "q1");
                    let out = self
                        .assigned_vector_reg(d.0)
                        .unwrap_or_else(|| "v0".to_string());
                    self.state
                        .emit_fmt(format_args!("    uabd v0.16b, {a}.16b, {b}.16b"));
                    self.state.emit("    uaddlp v0.8h, v0.16b");
                    self.state.emit("    uaddlp v0.4s, v0.8h");
                    self.state
                        .emit_fmt(format_args!("    uaddlp {out}.2d, v0.4s"));
                    if self.assigned_vector_reg(d.0).is_some() {
                        self.state.vector_values.insert(d.0);
                    } else {
                        self.store_vector_value_128(d, "q0");
                    }
                }
                true
            }
            IntrinsicOp::VecShlBytesI32x4 => {
                assert!(args.len() == 2, "byte shift arguments");
                let bytes = checked_vec_control(args.get(1), 1..=16, "byte shift count");
                if let Some(d) = dest {
                    let a = self.load_vector_value_128(&args[0], "q0");
                    let home = self.assigned_vector_reg(d.0);
                    let out = home.as_deref().unwrap_or("v0");
                    if bytes == 16 {
                        self.state
                            .emit_fmt(format_args!("    eor {out}.16b, {out}.16b, {out}.16b"));
                    } else {
                        self.state.emit("    eor v1.16b, v1.16b, v1.16b");
                        let offset = 16 - bytes;
                        self.state.emit_fmt(format_args!(
                            "    ext {out}.16b, v1.16b, {a}.16b, #{offset}"
                        ));
                    }
                    if home.is_some() {
                        self.state.vector_values.insert(d.0);
                    } else {
                        self.store_vector_value_128(d, "q0");
                    }
                }
                true
            }
            IntrinsicOp::VecShufdI32x4 => {
                if let Some(d) = dest {
                    let imm = checked_vec_control(args.get(1), 0..=255, "shuffle mask") as u8;
                    let a = self.load_vector_value_128(&args[0], "q1");
                    self.emit_neon128_pshufd(d, &a, imm);
                }
                true
            }
            IntrinsicOp::VecExtractLaneI32x4 => {
                assert!(args.len() == 2, "i32x4 extract: expects v, lane");
                let lane = checked_vec_control(args.get(1), 0..=3, "i32x4 extract lane");
                if let Some(d) = dest {
                    let a = self.load_vector_value_128(&args[0], "q0");
                    self.state
                        .emit_fmt(format_args!("    mov w0, {a}.s[{lane}]"));
                    self.store_x0_to(d);
                }
                true
            }
            IntrinsicOp::VecExtractLaneI64x2 => {
                if let Some(d) = dest {
                    let a = self.load_vector_value_128(&args[0], "q0");
                    let lane = match args.get(1) {
                        Some(Operand::Const(c)) => c.to_i64().unwrap_or(0) & 1,
                        _ => 0,
                    };
                    self.state
                        .emit_fmt(format_args!("    mov x0, {a}.d[{lane}]"));
                    self.store_x0_to(d);
                }
                true
            }
            IntrinsicOp::VecExtractLaneF32x4 => {
                if let Some(d) = dest {
                    let a = self.load_vector_value_128(&args[0], "q1");
                    let lane = match args.get(1) {
                        Some(Operand::Const(c)) => c.to_i64().unwrap_or(0) & 3,
                        _ => 0,
                    };
                    self.state
                        .emit_fmt(format_args!("    mov v0.s[0], {a}.s[{lane}]"));
                    self.store_float_reg(d, IrType::F32, "s0");
                }
                true
            }
            IntrinsicOp::VecExtractLaneF64x2 => {
                if let Some(d) = dest {
                    let a = self.load_vector_value_128(&args[0], "q1");
                    let lane = match args.get(1) {
                        Some(Operand::Const(c)) => c.to_i64().unwrap_or(0) & 1,
                        _ => 0,
                    };
                    self.state
                        .emit_fmt(format_args!("    mov v0.d[0], {a}.d[{lane}]"));
                    self.store_float_reg(d, IrType::F64, "d0");
                }
                true
            }
            _ => false,
        }
    }

    fn emit_neon128_pshufd(&mut self, d: &Value, a: &str, imm: u8) {
        let reg_dst = self.assigned_vector_reg(d.0);
        let out = reg_dst.as_deref().unwrap_or("v0");
        match imm {
            0x00 | 0x55 | 0xAA | 0xFF => {
                let lane = imm & 3;
                self.state
                    .emit_fmt(format_args!("    dup {out}.4s, {a}.s[{lane}]"));
            }
            0xE4 => {
                if out != a {
                    self.state
                        .emit_fmt(format_args!("    mov {out}.16b, {a}.16b"));
                }
            }
            0x44 => self
                .state
                .emit_fmt(format_args!("    dup {out}.2d, {a}.d[0]")),
            0xEE => self
                .state
                .emit_fmt(format_args!("    dup {out}.2d, {a}.d[1]")),
            0x39 => self
                .state
                .emit_fmt(format_args!("    ext {out}.16b, {a}.16b, {a}.16b, #4")),
            0x4E => self
                .state
                .emit_fmt(format_args!("    ext {out}.16b, {a}.16b, {a}.16b, #8")),
            0x93 => self
                .state
                .emit_fmt(format_args!("    ext {out}.16b, {a}.16b, {a}.16b, #12")),
            0x88 => self
                .state
                .emit_fmt(format_args!("    uzp1 {out}.4s, {a}.4s, {a}.4s")),
            0xDD => self
                .state
                .emit_fmt(format_args!("    uzp2 {out}.4s, {a}.4s, {a}.4s")),
            0xB1 => self
                .state
                .emit_fmt(format_args!("    rev64 {out}.4s, {a}.4s")),
            0x1B => {
                self.state.emit_fmt(format_args!("    rev64 v0.4s, {a}.4s"));
                self.state
                    .emit_fmt(format_args!("    ext {out}.16b, v0.16b, v0.16b, #8"));
            }
            0x50 => self
                .state
                .emit_fmt(format_args!("    zip1 {out}.4s, {a}.4s, {a}.4s")),
            0xFA => self
                .state
                .emit_fmt(format_args!("    zip2 {out}.4s, {a}.4s, {a}.4s")),
            0xA0 => self
                .state
                .emit_fmt(format_args!("    trn1 {out}.4s, {a}.4s, {a}.4s")),
            0xF5 => self
                .state
                .emit_fmt(format_args!("    trn2 {out}.4s, {a}.4s, {a}.4s")),
            _ => {
                for lane in 0..4 {
                    let src_lane = (imm >> (2 * lane)) & 3;
                    self.state
                        .emit_fmt(format_args!("    mov v0.s[{lane}], {a}.s[{src_lane}]"));
                }
                self.store_vector_value_128(d, "q0");
                return;
            }
        }
        if reg_dst.is_some() {
            self.state.vector_values.insert(d.0);
        } else {
            self.store_vector_value_128(d, "q0");
        }
    }

    // ---- F128 (long double / IEEE quad precision) soft-float helpers ----
    //
    // On AArch64, long double is IEEE 754 binary128 (16 bytes).
    // Hardware has no quad-precision FP ops, so we use compiler-rt/libgcc soft-float:
    //   Comparison: __eqtf2, __lttf2, __letf2, __gttf2, __getf2
    //   Arithmetic: __addtf3, __subtf3, __multf3, __divtf3
    //   Conversion: __extenddftf2 (f64->f128), __trunctfdf2 (f128->f64)
    // ABI: f128 passed/returned in Q registers (q0, q1). Int result in w0/x0.
}

/// These register-form vector operations have no AArch64 lowering.  The
/// vectorizer must gate them by target; if one reaches the backend, emit a
/// trap instead of silently using an uninitialized vector value.
fn unsupported_arm_vector_intrinsic(op: &IntrinsicOp) -> bool {
    matches!(
        op,
        IntrinsicOp::VecLoadF64x4
            | IntrinsicOp::VecLoadI32x8
            | IntrinsicOp::VecLoadStrided2I32x8
            | IntrinsicOp::VecLoadStrided2I32x4
            | IntrinsicOp::VecLoadStrided2CompactI32x4
            | IntrinsicOp::VecAddF64x4
            | IntrinsicOp::VecMulF64x4
            | IntrinsicOp::VecAddI32x8
            | IntrinsicOp::VecHorizontalAddF64x4
            | IntrinsicOp::VecHorizontalAddI32x8
            | IntrinsicOp::VecHorizontalXorI32x8
            | IntrinsicOp::VecZeroF64x4
            | IntrinsicOp::VecZeroI32x8
            | IntrinsicOp::VecAddF32x8
            | IntrinsicOp::VecBroadcastF32x8
            | IntrinsicOp::VecBroadcastF64x4
            | IntrinsicOp::VecBroadcastI32x8
            | IntrinsicOp::VecDivF32x8
            | IntrinsicOp::VecFmaF32x8
            | IntrinsicOp::VecFmaF64x4
            | IntrinsicOp::VecHorizontalAddF32x8
            | IntrinsicOp::VecHorizontalMaxI32x8
            | IntrinsicOp::VecHorizontalMinI32x8
            | IntrinsicOp::VecLoadF32x8
            | IntrinsicOp::VecMaddF32x8
            | IntrinsicOp::VecMaddF32x8Signed(..)
            | IntrinsicOp::VecMaddF64x4
            | IntrinsicOp::VecMaddF64x4Signed(..)
            | IntrinsicOp::VecMaxI32x8
            | IntrinsicOp::VecMinU32x8
            | IntrinsicOp::VecMaxU32x8
            | IntrinsicOp::VecMinI32x8
            | IntrinsicOp::VecMulF32x8
            | IntrinsicOp::VecMulI32x8
            | IntrinsicOp::VecRoundF32x8
            | IntrinsicOp::VecRoundF64x4
            | IntrinsicOp::VecSqrtF32x8
            | IntrinsicOp::VecStoreF32x8
            | IntrinsicOp::VecStoreF64x4
            | IntrinsicOp::VecStoreI32x8
            | IntrinsicOp::VecWidenAddI32x4ToI64x4
            | IntrinsicOp::VecWidenMaskedAddI32x4ToI64x4
            | IntrinsicOp::VecWidenAddValueI32x4ToI64x2
            | IntrinsicOp::VecWidenMaskedAddValueI32x4ToI64x2
            | IntrinsicOp::VecMaskedAddValueI32x4
    )
}

/// AArch64 PRFM operation for an `IntrinsicOp::Prefetch` payload: GCC's
/// `pftype[rw & 1][locality]` table from `aarch64.md` verbatim. Locality 1
/// is `L3KEEP` (not `L2KEEP`), and write intent keeps its locality
/// (`pst*` has the same four levels as `pld*`). The prefetch operation field
/// is a hint selector, so every arm is architecturally legal and cannot
/// fault.
pub(super) fn prefetch_prfop(payload: u8) -> &'static str {
    const PFTYPE: [[&str; 4]; 2] = [
        ["pldl1strm", "pldl3keep", "pldl2keep", "pldl1keep"],
        ["pstl1strm", "pstl3keep", "pstl2keep", "pstl1keep"],
    ];
    let hint = crate::ir::reexports::PrefetchHint::decode(payload);
    PFTYPE[usize::from(hint.write)][usize::from(hint.locality)]
}

fn emit_load_stack_guard_arm(cg: &mut ArmCodegen, dest: &Option<Value>) {
    use crate::backend::stack_protector::EffectiveStackGuard;
    let guard = cg.state.stack_protector_guard.clone();
    let (reg, offset) = match guard.as_ref() {
        Some(EffectiveStackGuard::Sysreg { reg, offset }) => (reg.as_str(), *offset),
        _ => ("tpidr_el0", 40),
    };
    cg.state.emit_fmt(format_args!("    mrs x0, {}", reg));
    if (-256..=255).contains(&offset) || (offset >= 0 && offset % 8 == 0 && offset <= 32760) {
        cg.state
            .emit_fmt(format_args!("    ldr x0, [x0, #{}]", offset));
    } else {
        cg.emit_load_imm64("x17", offset);
        cg.state.emit("    ldr x0, [x0, x17]");
    }
    cg.store_scalar_dest(dest, "x0");
}

#[cfg(test)]
mod prefetch_prfop_tests {
    use super::{prefetch_prfop, unsupported_arm_vector_intrinsic};
    use crate::ir::reexports::{IntrinsicOp, PrefetchHint};

    #[test]
    fn x86_only_vector_forms_are_not_silent_aarch64_operations() {
        for op in [
            IntrinsicOp::VecLoadStrided2I32x8,
            IntrinsicOp::VecLoadStrided2I32x4,
            IntrinsicOp::VecLoadStrided2CompactI32x4,
            IntrinsicOp::VecLoadI32x8,
            IntrinsicOp::VecMulF64x4,
            IntrinsicOp::VecStoreI32x8,
            IntrinsicOp::VecWidenMaskedAddValueI32x4ToI64x2,
        ] {
            assert!(unsupported_arm_vector_intrinsic(&op));
        }
        for op in [
            IntrinsicOp::VecLoadI32x4,
            IntrinsicOp::VecAddI32x4,
            IntrinsicOp::Prefetch(0),
        ] {
            assert!(!unsupported_arm_vector_intrinsic(&op));
        }
    }

    /// GCC 16 / aarch64-linux-gnu-gcc 14, measured for all eight forms.
    #[test]
    fn every_hint_maps_to_gccs_prfm_operation() {
        let expect = [
            ((false, 0), "pldl1strm"),
            ((false, 1), "pldl3keep"),
            ((false, 2), "pldl2keep"),
            ((false, 3), "pldl1keep"),
            ((true, 0), "pstl1strm"),
            ((true, 1), "pstl3keep"),
            ((true, 2), "pstl2keep"),
            ((true, 3), "pstl1keep"),
        ];
        for ((write, loc), op) in expect {
            assert_eq!(prefetch_prfop(PrefetchHint::new(write, loc).encode()), op);
        }
        // Every byte decodes to one of the eight (no panic, no fallback).
        for p in 0u8..=255 {
            assert_eq!(prefetch_prfop(p), prefetch_prfop(p & 7));
        }
    }
}

/// ARM's value-producing groups are memory-result-form only: their helpers
/// stage the destination as a pointer (`load_ptr_to_reg`) and store through
/// it, so an SSA-form result (dest, no dest_ptr) has no home to write.  That
/// shape must never come back as silence -- it must fail loudly.
#[cfg(test)]
mod intrinsic_destination_contract_tests {
    use super::*;
    use crate::backend::state::StackSlot;

    #[test]
    fn ssa_form_of_armed_value_ops_is_refused_not_silently_dropped() {
        let mut cg = ArmCodegen::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cg.emit_intrinsic_arm(
                &Some(Value(2)),
                &IntrinsicOp::Psubusb128,
                &None,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))],
            );
        }));
        let payload = result.expect_err("ARM silently accepted the SSA form again");
        let text = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_default();
        assert!(
            text.contains("Psubusb128"),
            "diagnostic lost the operation name: {text}"
        );
        assert!(!text.contains("{op:?}"), "literal format hole: {text}");
    }

    #[test]
    fn memory_result_form_of_armed_ops_still_emits() {
        let mut cg = ArmCodegen::new();
        for id in [0u32, 1] {
            cg.state.value_locations.insert(id, StackSlot(-32));
            cg.state.vector_values.insert(id);
        }
        cg.emit_intrinsic_arm(
            &None,
            &IntrinsicOp::Psubusb128,
            &Some(Value(3)),
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        assert!(
            cg.state.out.buf.contains("uqsub"),
            "dest_ptr form regressed: {}",
            cg.state.out.buf
        );
    }

    /// Psubusw128 has no AArch64 lowering (NEON's `uqsub .8h` is not wired):
    /// it must trap at runtime, not silently produce an uninitialized vector.
    #[test]
    fn unhandled_computations_trap_instead_of_silently_no_oping() {
        let mut cg = ArmCodegen::new();
        cg.emit_intrinsic_arm(
            &None,
            &IntrinsicOp::Psubusw128,
            &Some(Value(3)),
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        assert!(
            cg.state.out.buf.contains("brk"),
            "unhandled computation silently no-op'd again: {}",
            cg.state.out.buf
        );
    }
}

/// The packed fused multiply-add family (`[a, b, acc]`, see
/// `IntrinsicOp::VecFmaF64x2`) used to fall through to the `brk #0` of an
/// unhandled operation while `has_fma3()` admitted the contraction on
/// AArch64.  Every form must now lower to one accumulating instruction, with
/// the exact accumulator negation for the `a*b - acc` forms, and no staging
/// write may clobber an input that shares the destination's register.
#[cfg(test)]
mod neon_fused_multiply_add_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::backend::state::StackSlot;

    /// Emit `op` with operands v0 = a, v1 = b, v2 = acc and destination v3.
    /// `homes[i]` is the allocator register of value `i` (`None`: a stack
    /// slot).
    fn emit(op: IntrinsicOp, homes: [Option<u8>; 4]) -> String {
        let mut cg = ArmCodegen::new();
        for (id, home) in homes.iter().enumerate() {
            let id = id as u32;
            match home {
                Some(p) => {
                    cg.reg_assignments.insert(id, PhysReg(*p));
                }
                None => {
                    cg.state
                        .value_locations
                        .insert(id, StackSlot(-16 * (i64::from(id) + 1)));
                    cg.state.vector_values.insert(id);
                }
            }
        }
        cg.emit_intrinsic_arm(
            &Some(Value(3)),
            &op,
            &None,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(2)),
            ],
        );
        cg.state.out.buf.clone()
    }

    fn insns(text: &str) -> Vec<String> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect()
    }

    #[test]
    fn every_form_lowers_to_one_fused_instruction() {
        // (op, arrangement, accumulating mnemonic, accumulator negated)
        let forms = [
            (IntrinsicOp::VecFmaF64x2, "2d", "fmla", false),
            (IntrinsicOp::VecFnmaF64x2, "2d", "fmls", false),
            (IntrinsicOp::VecFmsF64x2, "2d", "fmla", true),
            (IntrinsicOp::VecFnmsF64x2, "2d", "fmls", true),
            (IntrinsicOp::VecFmaF32x4, "4s", "fmla", false),
            (IntrinsicOp::VecFnmaF32x4, "4s", "fmls", false),
            (IntrinsicOp::VecFmsF32x4, "4s", "fmla", true),
            (IntrinsicOp::VecFnmsF32x4, "4s", "fmls", true),
        ];
        for (op, arr, mnemonic, negated) in forms {
            // Register homes: a = v16, b = v17, acc = v18, dest = v19.
            let text = emit(op, [Some(40), Some(41), Some(42), Some(43)]);
            let got = insns(&text);
            let stage = if negated {
                format!("fneg v19.{arr}, v18.{arr}")
            } else {
                "mov v19.16b, v18.16b".to_string()
            };
            let fused = format!("{mnemonic} v19.{arr}, v16.{arr}, v17.{arr}");
            assert_eq!(got, vec![stage, fused], "{op:?}");
            // Stack homes: the fused instruction runs in the v0 scratch the
            // accumulator loads into, and the result is stored back.
            let text = emit(op, [None, None, None, None]);
            assert!(!text.contains("brk"), "{op:?} traps: {text}");
            let fused = format!("{mnemonic} v0.{arr}, v1.{arr}, v2.{arr}");
            assert!(text.contains(&fused), "{op:?}: {text}");
            assert_eq!(
                text.contains(&format!("fneg v0.{arr}, v0.{arr}")),
                negated,
                "{op:?}: {text}"
            );
            assert!(text.contains("str q0"), "{op:?} result not stored: {text}");
        }
    }

    #[test]
    fn destination_holding_the_accumulator_accumulates_in_place() {
        // dest shares acc's register (the accumulator dies here): no copy.
        let text = emit(
            IntrinsicOp::VecFmaF64x2,
            [Some(40), Some(41), Some(42), Some(42)],
        );
        assert_eq!(insns(&text), vec!["fmla v18.2d, v16.2d, v17.2d"]);
        // A negated accumulator is negated in place.
        let text = emit(
            IntrinsicOp::VecFnmsF32x4,
            [Some(40), Some(41), Some(42), Some(42)],
        );
        assert_eq!(
            insns(&text),
            vec!["fneg v18.4s, v18.4s", "fmls v18.4s, v16.4s, v17.4s"]
        );
    }

    #[test]
    fn staging_never_clobbers_an_input_sharing_the_destination() {
        // dest shares a's register (a dies here): `mov v16, acc` before the
        // fmla would destroy a, so the work happens in the v0 scratch.
        let text = emit(
            IntrinsicOp::VecFmaF64x2,
            [Some(40), Some(41), Some(42), Some(40)],
        );
        assert_eq!(
            insns(&text),
            vec![
                "mov v0.16b, v18.16b",
                "fmla v0.2d, v16.2d, v17.2d",
                "mov v16.16b, v0.16b",
            ]
        );
        // Same for b.
        let text = emit(
            IntrinsicOp::VecFnmaF32x4,
            [Some(40), Some(41), Some(42), Some(41)],
        );
        assert_eq!(
            insns(&text),
            vec![
                "mov v0.16b, v18.16b",
                "fmls v0.4s, v16.4s, v17.4s",
                "mov v17.16b, v0.16b",
            ]
        );
        // `x*y - x` with dest, acc and a in one register: negating the
        // accumulator in place would negate the multiplicand too.
        let text = emit(
            IntrinsicOp::VecFmsF64x2,
            [Some(40), Some(41), Some(40), Some(40)],
        );
        assert_eq!(
            insns(&text),
            vec![
                "fneg v0.2d, v16.2d",
                "fmla v0.2d, v16.2d, v17.2d",
                "mov v16.16b, v0.16b",
            ]
        );
        // The integer accumulators share the helper: smlal/sadalp with the
        // destination in a multiplicand's register.
        let text = emit(
            IntrinsicOp::VecSmlalLoI32x4,
            [Some(40), Some(41), Some(42), Some(41)],
        );
        assert_eq!(
            insns(&text),
            vec![
                "mov v0.16b, v16.16b",
                "smlal v0.2d, v17.2s, v18.2s",
                "mov v17.16b, v0.16b",
            ]
        );
    }
}

#[cfg(test)]
mod neon_128_vector_intrinsics_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::ir::reexports::IrConst;

    fn emit_reg_vec(op: IntrinsicOp, args: &[Operand], dest_phys: u8) -> String {
        let mut cg = ArmCodegen::new();
        for id in [0u32, 1, 2] {
            cg.reg_assignments.insert(id, PhysReg(40 + id as u8)); // v16, v17, v18
        }
        cg.reg_assignments.insert(3, PhysReg(dest_phys));
        cg.emit_intrinsic_arm(&Some(Value(3)), &op, &None, args);
        let text = cg.state.out.buf.clone();
        assert!(
            !text.contains("brk"),
            "{op:?} unexpectedly emitted brk:\n{text}"
        );
        crate::backend::arm::assembler::assemble_bytes(&format!(".text\n{text}"), None)
            .unwrap_or_else(|e| panic!("{op:?} failed AArch64 assembly ({e}):\n{text}"));
        text
    }

    #[test]
    fn all_128bit_neon_map_and_simd_ops_encode_cleanly_without_brk() {
        let v0 = Operand::Value(Value(0));
        let v1 = Operand::Value(Value(1));
        let v2 = Operand::Value(Value(2));
        for (op, expected) in [
            (IntrinsicOp::VecAddI8x16, "add v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecAddI16x8, "add v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecAddI64x2, "add v19.2d, v16.2d, v17.2d"),
            (IntrinsicOp::VecSubI8x16, "sub v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecSubI16x8, "sub v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecSubI32x4, "sub v19.4s, v16.4s, v17.4s"),
            (IntrinsicOp::VecSubI64x2, "sub v19.2d, v16.2d, v17.2d"),
            (IntrinsicOp::VecMulI16x8, "mul v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecSubSatU16x8, "uqsub v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecAndI8x16, "and v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecOrI16x8, "orr v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecXorI32x4, "eor v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecXorF64x2, "eor v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecMinU8x16, "umin v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecMaxU8x16, "umax v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecMinI16x8, "smin v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecMaxI16x8, "smax v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecMinU16x8, "umin v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecMaxU16x8, "umax v19.8h, v16.8h, v17.8h"),
            (IntrinsicOp::VecMinF32x4, "bsl v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecMaxF64x2, "bsl v19.16b, v16.16b, v17.16b"),
            (IntrinsicOp::VecSadbwU8x16, "uaddlp v19.2d, v0.4s"),
        ] {
            let text = emit_reg_vec(op, &[v0.clone(), v1.clone()], 43);
            assert!(
                text.contains(expected),
                "{op:?} missing `{expected}`:\n{text}"
            );
        }
        // Aliasing FP min/max (dest == v16) must fall back to scratch v2.
        let alias_min = emit_reg_vec(IntrinsicOp::VecMinF32x4, &[v0.clone(), v1.clone()], 40);
        assert!(
            alias_min.contains("bsl v2.16b, v16.16b, v17.16b"),
            "aliasing VecMinF32x4 must use scratch v2:\n{alias_min}"
        );

        // Compares across all 6 predicates + destination-aliases-input safety.
        for pred in [0i32, 1, 2, 4, 5, 6] {
            let c = Operand::Const(IrConst::I32(pred));
            for op in [
                IntrinsicOp::VecCmpI8x16,
                IntrinsicOp::VecCmpI16x8,
                IntrinsicOp::VecCmpI32x4,
                IntrinsicOp::VecCmpI64x2,
                IntrinsicOp::VecCmpF32x4,
                IntrinsicOp::VecCmpF64x2,
            ] {
                let _ = emit_reg_vec(op, &[v0.clone(), v1.clone(), c.clone()], 40);
            }
        }

        // Blendv across all widths, including destination aliasing true_val (v17) and mask (v18).
        for (op, suffix, shift) in [
            (IntrinsicOp::VecBlendvI8x16, "16b", 7),
            (IntrinsicOp::VecBlendvI16x8, "16b", 7),
            (IntrinsicOp::VecBlendvI32x4, "4s", 31),
            (IntrinsicOp::VecBlendvF32x4, "4s", 31),
            (IntrinsicOp::VecBlendvF64x2, "2d", 63),
        ] {
            for (dest_phys, dst_reg) in [(40u8, "v2"), (41, "v2"), (42, "v18"), (43, "v19")] {
                let text = emit_reg_vec(op, &[v0.clone(), v1.clone(), v2.clone()], dest_phys);
                let expected_sshr = format!("sshr {dst_reg}.{suffix}, v18.{suffix}, #{shift}");
                let expected_bsl = format!("bsl {dst_reg}.16b, v17.16b, v16.16b");
                assert!(text.contains(&expected_sshr), "{op:?}:\n{text}");
                assert!(text.contains(&expected_bsl), "{op:?}:\n{text}");
            }
        }

        // Shifts (0, in-range, and out-of-range), broadcasts, and shufflevector.
        for shift in [0i32, 3, 32] {
            let c = Operand::Const(IrConst::I32(shift));
            for op in [
                IntrinsicOp::VecShlI16x8,
                IntrinsicOp::VecLShrI32x4,
                IntrinsicOp::VecAShrI32x4,
                IntrinsicOp::VecShlI64x2,
            ] {
                let _ = emit_reg_vec(op, &[v0.clone(), c.clone()], 43);
            }
        }
        for (imm, needle) in [
            (0x1B, "ext v16.16b, v0.16b, v0.16b, #8"),
            (0x39, "ext v16.16b, v16.16b, v16.16b, #4"),
            (0x4E, "ext v16.16b, v16.16b, v16.16b, #8"),
            (0x93, "ext v16.16b, v16.16b, v16.16b, #12"),
            (0x88, "uzp1 v16.4s, v16.4s, v16.4s"),
            (0xDD, "uzp2 v16.4s, v16.4s, v16.4s"),
            (0xB1, "rev64 v16.4s, v16.4s"),
            (0xEE, "dup v16.2d, v16.d[1]"),
            (0x55, "dup v16.4s, v16.s[1]"),
            (0x27, "mov v0.s[0], v16.s[3]"),
        ] {
            let shuf = emit_reg_vec(
                IntrinsicOp::VecShufdI32x4,
                &[v0.clone(), Operand::Const(IrConst::I32(imm))],
                40,
            );
            assert!(shuf.contains(needle), "imm={imm:#x}:\n{shuf}");
        }
    }
}

/// `ldr`/`str` encode only the scaled unsigned immediate (`size * 0..=4095`);
/// an unscaled offset in `-256..=255` is `ldur`/`stur`.  These tests pin the
/// mnemonic for every offset class and run each emission through lccc's own
/// AArch64 assembler, so a mis-spelled addressing mode fails here rather than
/// in the gas-based CI contract.
#[cfg(test)]
mod vec_addr_mode_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::ir::reexports::IrConst;

    fn codegen() -> ArmCodegen {
        let mut cg = ArmCodegen::new();
        cg.reg_assignments.insert(1, PhysReg(9)); // base  -> x9
        cg.reg_assignments.insert(2, PhysReg(11)); // offset value -> x11
        cg.reg_assignments.insert(3, PhysReg(40)); // vector -> v16
        cg
    }

    fn check(cg: &ArmCodegen, op: IntrinsicOp) -> String {
        let text = cg.state.out.buf.clone();
        assert!(!text.contains("brk"), "{op:?} emitted brk:\n{text}");
        crate::backend::arm::assembler::assemble_bytes(&format!(".text\n{text}"), None)
            .unwrap_or_else(|e| panic!("{op:?} failed AArch64 assembly ({e}):\n{text}"));
        text
    }

    fn load(op: IntrinsicOp, offset: Operand) -> String {
        let mut cg = codegen();
        cg.emit_intrinsic_arm(
            &Some(Value(3)),
            &op,
            &None,
            &[Operand::Value(Value(1)), offset],
        );
        check(&cg, op)
    }

    fn store(offset: Operand) -> String {
        let op = IntrinsicOp::VecStoreI32x4;
        let mut cg = codegen();
        cg.emit_intrinsic_arm(
            &None,
            &op,
            &Some(Value(1)),
            &[Operand::Value(Value(3)), Operand::Value(Value(1)), offset],
        );
        check(&cg, op)
    }

    fn k(n: i64) -> Operand {
        Operand::Const(IrConst::I64(n))
    }

    #[test]
    fn sixteen_byte_accesses_scale_by_sixteen() {
        let t = load(IntrinsicOp::VecLoadI32x4, k(32));
        assert!(t.contains("ldr q16, [x9, #32]"), "{t}");
        let t = load(IntrinsicOp::VecLoadI32x4, k(65520));
        assert!(t.contains("ldr q16, [x9, #65520]"), "{t}");
        // Not a multiple of 16: unscaled, and only `ldur` encodes it.
        let t = load(IntrinsicOp::VecLoadI32x4, k(4));
        assert!(t.contains("ldur q16, [x9, #4]"), "{t}");
        let t = load(IntrinsicOp::VecLoadI32x4, k(-16));
        assert!(t.contains("ldur q16, [x9, #-16]"), "{t}");
        let t = load(IntrinsicOp::VecLoadI32x4, k(-256));
        assert!(t.contains("ldur q16, [x9, #-256]"), "{t}");
        let t = load(IntrinsicOp::VecLoadI32x4, k(255));
        assert!(t.contains("ldur q16, [x9, #255]"), "{t}");
    }

    #[test]
    fn eight_byte_accesses_scale_by_eight() {
        let t = load(IntrinsicOp::VecLoadWidenI32ToI64x2, k(8));
        assert!(t.contains("ldr d0, [x9, #8]"), "{t}");
        let t = load(IntrinsicOp::VecLoadWidenI32ToI64x2, k(32760));
        assert!(t.contains("ldr d0, [x9, #32760]"), "{t}");
        // A multiple of 8 would scale for `d` but not for `q`: still `ldr`.
        let t = load(IntrinsicOp::VecLoadWidenI32ToI64x2, k(16));
        assert!(t.contains("ldr d0, [x9, #16]"), "{t}");
        let t = load(IntrinsicOp::VecLoadWidenI32ToI64x2, k(4));
        assert!(t.contains("ldur d0, [x9, #4]"), "{t}");
        let t = load(IntrinsicOp::VecLoadWidenI32ToI64x2, k(-8));
        assert!(t.contains("ldur d0, [x9, #-8]"), "{t}");
    }

    #[test]
    fn stores_mirror_the_loads() {
        let t = store(k(48));
        assert!(t.contains("str q16, [x9, #48]"), "{t}");
        let t = store(k(-16));
        assert!(t.contains("stur q16, [x9, #-16]"), "{t}");
        let t = store(k(8));
        assert!(t.contains("stur q16, [x9, #8]"), "{t}");
    }

    #[test]
    fn out_of_range_offsets_are_materialized() {
        // Scaled range exhausted: stage through x10.
        let t = load(IntrinsicOp::VecLoadI32x4, k(65536));
        assert!(t.contains("ldr q16, [x9, x0]"), "{t}");
        // In `add`'s range but neither scaled (not a multiple of 16) nor
        // unscaled (above 255): one add.
        let t = load(IntrinsicOp::VecLoadI32x4, k(4004));
        assert!(t.contains("add x10, x9, #4004"), "{t}");
        assert!(t.contains("ldr q16, [x10]"), "{t}");
        // Beyond `add`'s range: the constant goes through x0.
        let t = load(IntrinsicOp::VecLoadI32x4, k(-300));
        assert!(t.contains("ldr q16, [x9, x0]"), "{t}");
    }

    #[test]
    fn register_offsets_and_zero_offsets_stay_scaled() {
        let t = load(IntrinsicOp::VecLoadI32x4, Operand::Value(Value(2)));
        assert!(t.contains("ldr q16, [x9, x11]"), "{t}");
        let t = load(IntrinsicOp::VecLoadI32x4, k(0));
        assert!(t.contains("ldr q16, [x9]"), "{t}");
        // A register offset that happens to be the base register itself is
        // still a register offset.
        let t = load(IntrinsicOp::VecLoadI32x4, Operand::Value(Value(1)));
        assert!(t.contains("ldr q16, [x9, x9]"), "{t}");
    }
}

#[cfg(test)]
mod prefix_scan_emitter_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::ir::reexports::IrConst;

    #[test]
    fn scan_extract_rejects_malformed_controls_before_emission() {
        let invalid = [
            Operand::Const(IrConst::I128((1i128 << 80) + 3)),
            Operand::Const(IrConst::I64((1i64 << 32) + 3)),
            Operand::Const(IrConst::I32(-1)),
            Operand::Const(IrConst::I32(4)),
            Operand::Const(IrConst::F64(0.0)),
            Operand::Value(Value(9)),
        ];
        let mut controls: Vec<Vec<Operand>> = invalid
            .into_iter()
            .map(|lane| vec![Operand::Value(Value(0)), lane])
            .collect();
        controls.extend([
            vec![],
            vec![Operand::Value(Value(0))],
            vec![
                Operand::Value(Value(0)),
                Operand::Const(IrConst::I32(0)),
                Operand::Const(IrConst::I32(1)),
            ],
        ]);
        for args in controls {
            for dest in [Some(Value(1)), None] {
                let mut cg = ArmCodegen::new();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cg.emit_intrinsic_arm(&dest, &IntrinsicOp::VecExtractLaneI32x4, &None, &args);
                }));
                assert!(result.is_err(), "malformed extract accepted: {args:?}");
                assert!(
                    cg.state.out.buf.is_empty(),
                    "malformed extract emitted partial code"
                );
            }
        }
    }

    #[test]
    fn scan_extract_neon_uses_exact_lane_at_every_valid_control() {
        for lane in 0..4 {
            let mut cg = ArmCodegen::new();
            cg.reg_assignments.insert(0, PhysReg(40));
            cg.reg_assignments.insert(1, PhysReg(19));
            cg.emit_intrinsic_arm(
                &Some(Value(1)),
                &IntrinsicOp::VecExtractLaneI32x4,
                &None,
                &[Operand::Value(Value(0)), Operand::Const(IrConst::I32(lane))],
            );
            let text = &cg.state.out.buf;
            assert!(text.contains(&format!("mov w0, v16.s[{lane}]")), "{text}");
            crate::backend::arm::assembler::assemble_bytes(&format!(".text\n{text}"), None)
                .expect("exact lane extraction encoding");
        }
    }

    #[test]
    fn scan_neon_controls_reject_wide_constants_instead_of_truncating() {
        for (op, args) in [
            (
                IntrinsicOp::VecShlBytesI32x4,
                vec![
                    Operand::Value(Value(0)),
                    Operand::Const(IrConst::I128((1i128 << 80) + 4)),
                ],
            ),
            (
                IntrinsicOp::VecLoadWidenU16ToI32x4,
                vec![
                    Operand::Value(Value(0)),
                    Operand::Const(IrConst::I64(0)),
                    Operand::Const(IrConst::I128((1i128 << 80) + 8)),
                ],
            ),
            (
                IntrinsicOp::VecLoadWidenI16ToI32x4,
                vec![
                    Operand::Value(Value(0)),
                    Operand::Const(IrConst::I128((1i128 << 80) + 8)),
                    Operand::Const(IrConst::I64(8)),
                ],
            ),
        ] {
            let mut cg = ArmCodegen::new();
            cg.reg_assignments.insert(0, PhysReg(0));
            cg.reg_assignments.insert(1, PhysReg(40));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cg.emit_intrinsic_arm(&Some(Value(1)), &op, &None, &args);
            }));
            assert!(
                result.is_err(),
                "{op:?} silently truncated a wide control: {}",
                cg.state.out.buf
            );
            assert!(
                cg.state.out.buf.is_empty(),
                "malformed intrinsic emitted a partial result"
            );
        }
    }

    #[test]
    fn scan_neon_shuffle_controls_reject_malformed_masks_before_emission() {
        for mask in [
            Operand::Const(IrConst::I128((1i128 << 80) + 0xe4)),
            Operand::Const(IrConst::I64((1i64 << 32) + 0xe4)),
            Operand::Const(IrConst::I32(-1)),
            Operand::Const(IrConst::I64(256)),
            Operand::Const(IrConst::F64(0.0)),
            Operand::Value(Value(9)),
        ] {
            let mut cg = ArmCodegen::new();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cg.emit_intrinsic_arm(
                    &Some(Value(1)),
                    &IntrinsicOp::VecShufdI32x4,
                    &None,
                    &[Operand::Value(Value(0)), mask],
                );
            }));
            assert!(result.is_err());
            assert!(
                cg.state.out.buf.is_empty(),
                "malformed mask emitted a partial result"
            );
        }
    }

    #[test]
    fn scan_neon_widening_displacements_are_eight_byte_scaled() {
        for op in [
            IntrinsicOp::VecLoadWidenU16ToI32x4,
            IntrinsicOp::VecLoadWidenI16ToI32x4,
        ] {
            for (offset, disp, expected) in [
                (Operand::Const(IrConst::I64(0)), 8, "ldr d16, [x19, #8]"),
                (Operand::Const(IrConst::I64(8)), 1, "ldur d16, [x19, #9]"),
                (Operand::Const(IrConst::I64(0)), -8, "ldur d16, [x19, #-8]"),
                (Operand::Const(IrConst::I64(16)), -8, "ldr d16, [x19, #8]"),
                (
                    Operand::Const(IrConst::I64(0)),
                    32760,
                    "ldr d16, [x19, #32760]",
                ),
                (Operand::Value(Value(2)), 7, "ldr d16, [x0]"),
            ] {
                let mut cg = ArmCodegen::new();
                cg.reg_assignments.insert(0, PhysReg(19));
                cg.reg_assignments.insert(1, PhysReg(40));
                cg.reg_assignments.insert(2, PhysReg(20));
                cg.emit_intrinsic_arm(
                    &Some(Value(1)),
                    &op,
                    &None,
                    &[
                        Operand::Value(Value(0)),
                        offset,
                        Operand::Const(IrConst::I64(disp)),
                    ],
                );
                assert!(
                    cg.state.out.buf.contains(expected),
                    "expected {expected}: {}",
                    cg.state.out.buf
                );
                assert!(cg.state.vector_values.contains(&1));
                crate::backend::arm::assembler::assemble_bytes(
                    &format!(".text\n{}", cg.state.out.buf),
                    None,
                )
                .expect("displaced widening encoding");
            }
        }
    }

    #[test]
    fn scan_byte_shifts_and_exact_widening_loads_encode_on_neon() {
        for bytes in [1, 4, 8, 15, 16] {
            for dest in [40, 41] {
                let mut cg = ArmCodegen::new();
                cg.reg_assignments.insert(0, PhysReg(40));
                cg.reg_assignments.insert(1, PhysReg(dest));
                cg.emit_intrinsic_arm(
                    &Some(Value(1)),
                    &IntrinsicOp::VecShlBytesI32x4,
                    &None,
                    &[
                        Operand::Value(Value(0)),
                        Operand::Const(IrConst::I32(bytes)),
                    ],
                );
                let text = cg.state.out.buf;
                assert!(!text.contains("str ") && !text.contains("brk"), "{text}");
                crate::backend::arm::assembler::assemble_bytes(&format!(".text\n{text}"), None)
                    .expect("scan shift encoding");
            }
        }
        for (op, widen) in [
            (IntrinsicOp::VecLoadWidenU16ToI32x4, "ushll"),
            (IntrinsicOp::VecLoadWidenI16ToI32x4, "sshll"),
        ] {
            let mut cg = ArmCodegen::new();
            cg.reg_assignments.insert(0, PhysReg(0));
            cg.reg_assignments.insert(1, PhysReg(40));
            cg.emit_intrinsic_arm(
                &Some(Value(1)),
                &op,
                &None,
                &[Operand::Value(Value(0)), Operand::Const(IrConst::I64(0))],
            );
            let text = cg.state.out.buf;
            assert!(text.contains("ldr d16,") && text.contains(widen), "{text}");
            assert!(!text.contains("ldr q") && !text.contains("str "), "{text}");
            crate::backend::arm::assembler::assemble_bytes(&format!(".text\n{text}"), None)
                .expect("scan widening encoding");
        }
    }
}
