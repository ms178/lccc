//! AVX-512 / SIMD intrinsic emission for the generic SIMD family
//! (`__lccc_simd{128|256|512}_{i|ps|pd}_{mnemonic}`) and the 128/256-bit FP
//! intrinsics that previously compiled as scalar header loops.
//!
//! Register discipline (soundness rules):
//! - Every op starts with `flush_pending_vec_store_impl()` +
//!   `invalidate_vec_peephole()`: this clears the 128/256-bit register caches,
//!   so ZMM scratch usage can never alias a cached XMM/YMM value.
//! - The op's RESULT is then registered in `vec_live_regs` (like the 128-bit
//!   SSE path), so consecutive same-width ops reuse the register.
//! - Mask (opmask) values are plain scalars in GPRs; k1 is a per-op scratch
//!   register that never survives an intrinsic (kmov in -> use -> kmov out).

use super::emit::X86Codegen;
use crate::backend::x86_common::{FmaRoleOrder, fma_role_order};
use crate::ir::reexports::{Instruction, IntrinsicOp, IrConst, Operand, Value};

/// FMA3 places `args = [a, b, c]` differently for each digit triple; see
/// `crate::backend::x86_common::{FmaRoleOrder, fma_role_order}`, which owns
/// the table, the SDM pseudocode it follows, the opcode bytes that identify
/// each permutation, and the exhaustive enumeration of legal placements.
/// Both backends emit these instructions, so the table is shared rather than
/// restated per target.
impl X86Codegen {
    /// The register the 512-bit object `value` lives in, if it lives in
    /// one (`backend::x86_zmm_homes`). Such an object has no stack slot:
    /// every emitter that may meet one asks here before it looks for memory.
    pub(super) fn zmm_home(&self, value: u32) -> Option<&'static str> {
        if self.zmm_homes.is_empty() {
            return None;
        }
        self.zmm_homes
            .get(&value)
            .map(|&register| crate::backend::x86_zmm_homes::home_name(register))
    }

    /// [`Self::zmm_home`] of an operand.
    pub(super) fn zmm_home_of(&self, operand: &Operand) -> Option<&'static str> {
        match operand {
            Operand::Value(value) => self.zmm_home(value.0),
            Operand::Const(_) => None,
        }
    }

    /// Whether the destination or one of the first `sources` arguments of
    /// an operation lives in a register.
    fn zmm_home_among(&self, dest_ptr: Option<&Value>, args: &[Operand], sources: usize) -> bool {
        !self.zmm_homes.is_empty()
            && (dest_ptr.is_some_and(|ptr| self.zmm_home(ptr.0).is_some())
                || args
                    .iter()
                    .take(sources)
                    .any(|arg| self.zmm_home_of(arg).is_some()))
    }

    /// The register a 512-bit source is read from: its home, or `scratch`
    /// once the value has been loaded there.
    fn zmm_source(&mut self, arg: &Operand, scratch: &'static str) -> &'static str {
        match self.zmm_home_of(arg) {
            Some(home) => home,
            None => {
                self.evex_load_arg_to(arg, scratch);
                scratch
            }
        }
    }

    /// A 512-bit source as the register-or-memory operand of an
    /// instruction: its home, its memory where that can be named, or
    /// `scratch` once the value has been loaded there.
    fn zmm_source_rm(&mut self, arg: &Operand, scratch: &'static str) -> String {
        if let Some(home) = self.zmm_home_of(arg) {
            return format!("%{home}");
        }
        if let Some(memory) = self.evex_arg_mem(arg) {
            return memory;
        }
        self.evex_load_arg_to(arg, scratch);
        format!("%{scratch}")
    }

    /// The register a 512-bit result is computed in: the home of
    /// `dest_ptr`, or `%zmm0`, which [`Self::zmm_commit`] stores.
    fn zmm_target(&self, dest_ptr: &Value) -> &'static str {
        self.zmm_home(dest_ptr.0).unwrap_or("zmm0")
    }

    /// The result of an operation is in `target`: bring it to `dest_ptr`
    /// unless `target` is its home.
    fn zmm_commit(&mut self, dest_ptr: &Value, target: &'static str) {
        if self.zmm_home(dest_ptr.0) != Some(target) {
            self.evex_store_dest_from(dest_ptr, target);
        }
    }

    /// The register of an operation whose destination is also one of its
    /// sources (`vpternlogd`, `vpdpbusd`, the FMA forms): the home of
    /// `dest_ptr` when the instruction can be computed there, `%zmm0`
    /// otherwise. `tied` is in that register when this returns.
    ///
    /// A result may share its register with a source that dies at the
    /// operation. When that source is `tied` the instruction runs in
    /// place; when it is another one, bringing `tied` to the home would
    /// overwrite it, and the result goes through `%zmm0`.
    fn zmm_tied_target(
        &mut self,
        dest_ptr: &Value,
        tied: &Operand,
        others: &[&Operand],
    ) -> &'static str {
        let home = self.zmm_home(dest_ptr.0);
        let target = match home {
            Some(home)
                if self.zmm_home_of(tied) == Some(home)
                    || others
                        .iter()
                        .all(|other| self.zmm_home_of(other) != Some(home)) =>
            {
                home
            }
            _ => "zmm0",
        };
        if self.zmm_home_of(tied) != Some(target) {
            self.evex_load_arg_to(tied, target);
        }
        target
    }

    /// Load a 512-bit operand into a ZMM register.
    /// Honors vec_live_regs (register-held values) and direct slot addressing.
    fn evex_load_arg_to(&mut self, arg: &Operand, zmm: &'static str) {
        // Every path below writes the named register at its full width,
        // also when the op's RESULT is narrow or scalar (a 512-bit source
        // read by `vextract*`, a mask compare, a movemask).  What that does
        // to the upper state is read off the text (`x86_vzeroupper`), which
        // is where a rule by result width or by opcode name went wrong.
        let value_id = match arg {
            Operand::Value(v) => Some(v.0),
            Operand::Const(_) => None,
        };
        if let Some(home) = self.zmm_home_of(arg) {
            // The object is its register. It is read whole or not at all:
            // `x86_zmm_homes::signature` lists no position that reads a part.
            assert!(
                zmm.starts_with("zmm"),
                "x86 codegen: a 512-bit object in %{home} is read {zmm} wide"
            );
            if home != zmm {
                self.state
                    .emit_fmt(format_args!("    vmovdqa64 %{}, %{}", home, zmm));
                self.state.vec_evict_bank(zmm);
            }
            return;
        }
        if let Operand::Value(v) = arg {
            // Width-narrowed claim: `vec_live_regs` is polyglot (an `%xmmN`
            // claim from a 128-bit producer, `%ymmN` from a 256-bit one), so
            // this EVEX.512 consumer must only accept a `%zmm` claim. A raw
            // read here would splice `%xmm3` into a `zmm0` operand -- an
            // illegal mixed encoding the emitter never checks for.
            if let Some(held) = self.state.vec_live_zmm(v.0) {
                if held != zmm {
                    self.state
                        .emit_fmt(format_args!("    vmovdqa64 %{}, %{}", held, zmm));
                    // The move-aside overwrote `zmm`: every OTHER value's
                    // claim on that bank just died. `sse_load_arg` and
                    // `avx_load_arg_to` already do this; the EVEX loader did
                    // not, which let a stale `%zmm0` claim survive a fresh
                    // load and made `vpcmp* zmm` read operand A as operand B.
                    self.state.vec_evict_bank_except(zmm, v.0);
                }
                return;
            }
            if let Some(mem) = self.value_ptr_mem_operand(v.0) {
                self.state
                    .emit_fmt(format_args!("    vmovdqu64 {}, %{}", mem, zmm));
                self.state.vec_evict_bank_except(zmm, v.0);
                return;
            }
        }
        self.operand_to_reg(arg, "rax");
        self.state
            .emit_fmt(format_args!("    vmovdqu64 (%rax), %{}", zmm));
        // A fresh load into `zmm` clobbers that bank. Evict every OTHER
        // value's stale claim, exactly as `vec_evict_bank_except`'s contract
        // requires (see backend/state.rs). Keep `arg`'s own claim, if any.
        self.state
            .vec_evict_bank_except(zmm, value_id.unwrap_or(u32::MAX));
    }

    fn evex_load_arg(&mut self, arg: &Operand) {
        self.evex_load_arg_to(arg, "zmm0");
    }

    /// Width-dispatching vector load: picks the 16/32/64-byte loader from the
    /// target register name. NEVER load a 64-byte value into xmm/ymm scratch
    /// (overreads the source slot).
    pub(super) fn simd_load_arg_to(&mut self, arg: &Operand, reg: &'static str) {
        if reg.starts_with("zmm") {
            self.evex_load_arg_to(arg, reg);
        } else if reg.starts_with("ymm") {
            self.avx_load_arg_to(arg, reg);
        } else {
            self.sse_load_arg(arg, reg);
        }
    }

    /// Store %zmm0 to the 512-bit destination slot and record the register
    /// as live for `dest_ptr` so the next op in the chain reuses it.
    fn evex_store_dest(&mut self, dest_ptr: &Value) {
        self.evex_store_dest_from(dest_ptr, "zmm0");
    }

    /// Store the 512-bit register `src` to `dest_ptr` and claim it live.
    ///
    /// SA-11 at 512 bits: `evex_store_dest` hard-coding `%zmm0` is right for
    /// every EVEX op that leaves its result there, but NOT for the FMA digit
    /// permutations -- 213 writes `%zmm1` and 231 writes `%zmm2`, exactly as
    /// their VEX counterparts do.  Emitted before this split (a=3,b=5,c=7):
    ///
    /// ```text
    /// vfmadd213ps %zmm2, %zmm0, %zmm1     # result in zmm1
    /// vmovdqu64   %zmm0, (%rax)           # ... but zmm0 (= a) is stored
    /// ```
    ///
    /// The callers that need a non-`%zmm0` destination say so explicitly
    /// rather than the store guessing, which is what keeps the other ~40
    /// EVEX emitters on the cheap one-argument form.
    fn evex_store_dest_from(&mut self, dest_ptr: &Value, src: &'static str) {
        if let Some(home) = self.zmm_home(dest_ptr.0) {
            // No claim: the home is where the value is, and a claim on a
            // scratch register would outlive the next write of the home.
            if home != src {
                self.state
                    .emit_fmt(format_args!("    vmovdqa64 %{}, %{}", src, home));
            }
            return;
        }
        self.evex_write_memory_from(dest_ptr, src);
        self.state.vec_claim_live_reg(dest_ptr.0, src);
    }

    /// Write the 512-bit register `src` to the 64 bytes `dest_ptr` is the
    /// address of, and claim nothing: `src` may be a register that goes on
    /// to hold other values (a home).
    fn evex_write_memory_from(&mut self, dest_ptr: &Value, src: &'static str) {
        if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
            self.state
                .emit_fmt(format_args!("    vmovdqu64 %{}, {}", src, mem));
        } else {
            self.value_to_reg(dest_ptr, "rax");
            self.state
                .emit_fmt(format_args!("    vmovdqu64 %{}, (%rax)", src));
        }
    }

    /// Whether arg[0] may be folded as a memory operand (never if the value is
    /// still provably in a register — its slot may be stale).
    fn evex_arg_mem(&mut self, arg: &Operand) -> Option<String> {
        match arg {
            // An object in a register has no memory to fold.
            Operand::Value(v) if self.zmm_home(v.0).is_some() => None,
            Operand::Value(v) => {
                // Width-filtered presence: a claim is a promise about the
                // BANK, valid at every width, so any spelling here means
                // "already in a register" -- going through the accessors keeps
                // every claim read in one idiom.
                if self.state.vec_live_xmm(v.0).is_some()
                    || self.state.vec_live_ymm(v.0).is_some()
                    || self.state.vec_live_zmm(v.0).is_some()
                {
                    return None;
                }
                // LAZY-FLUSH SOUNDNESS: a deferred result for this value has
                // not reached its slot yet, so folding it as a memory operand
                // would read a never-written slot. Commit the store first:
                // the slot is then valid AND the fold is still profitable.
                //
                // Refusing the fold instead (returning `None`) is also sound
                // but costs more: the caller then loads the value into a
                // register, and the value ends up stored twice, which is +2
                // instructions in tests/regression/i686_over_aligned_struct_arg.c.
                //
                // Without this guard at all, keeping a pending store alive
                // across `emit_avx_fp_256_op` made `_mm256_cvtps_pd` and
                // `_mm256_cvtepi32_pd` read an unwritten slot and produce
                // zeros (caught by tests/intrinsics/cases/t256_fp.c).
                if self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0) {
                    self.flush_pending_vec_store_impl();
                }
                self.operand_ptr_mem_operand(arg)
            }
            _ => None,
        }
    }

    /// RIP-relative memory operand for the SECOND source of a `vpcmp*`
    /// mask compare, when that source is a plain `GlobalAddr`.
    ///
    /// Every EVEX `VPCMP{B,W,D,Q}` / `VPCMPU{B,W,D,Q}` form accepts an
    /// unaligned `m128/m256/m512` src2 — this is exactly what GCC 16.2 emits
    /// (`vpcmpb $0, B(%rip), %xmm0, %k0`) and why EVEX memory operands need
    /// no alignment contract.  Folding it removes the `leaq B(%rip),%rax`
    /// plus `vmovdqu (%rax),%reg_b` pair from every runtime mask compare.
    ///
    /// Fail-closed, and deliberately NARROWER than `evex_arg_mem` (which is
    /// about stack slots and would flush a deferred store): the operand must
    /// have a UNIQUE `GlobalAddr` definition (`get_defining_instruction`
    /// refuses multi-def phi residue), must not be TLS, must not be
    /// register-held, and it refuses while ANY deferred store/memfold is
    /// still outstanding.  Anything else takes the ordinary two-register
    /// path unchanged.
    /// A `GlobalAddr` is a pure ADDRESS computation; the forwarding pass that
    /// produced it already proved the object's bytes are readable at this
    /// program point, so reading them as src2 cannot introduce a fault.
    fn mask_cmp_global_mem(&self, arg: &Operand) -> Option<String> {
        let Operand::Value(v) = arg else {
            return None;
        };
        if self.state.vec_live_xmm(v.0).is_some()
            || self.state.vec_live_ymm(v.0).is_some()
            || self.state.vec_live_zmm(v.0).is_some()
        {
            return None;
        }
        // A deferred store or memfold is an UNCOMMITTED write whose flush
        // could land between this instruction's two memory reads.  The IR
        // alias proof already excludes writes to this object, but a
        // pending emitter-level write is not visible to that pass.  The
        // guard is deliberately COARSE (ANY pending write, not just one
        // targeting this global): a per-object emitter alias map does not
        // exist and would cost an extra lookup per compare.  Measured to
        // cost nothing on the 192 runtime cases, so fail-closed wins.
        if self.state.pending_vec_store.is_some() || self.state.pending_vec_memfold.is_some() {
            return None;
        }
        let Instruction::GlobalAddr { name, .. } = self.get_defining_instruction(v.0)? else {
            return None;
        };
        if self.state.tls_symbols.contains(name) {
            return None;
        }
        // `emit_global_addr_impl` routes PIC / weak-extern / shared-library
        // data through `sym@GOTPCREL(%rip)` (a POINTER load), which cannot be
        // used as an EVEX memory src2.  Versioned symbol names carry an `@`
        // suffix that the plain emitter would emit verbatim.  Both shapes
        // take the ordinary two-register path instead of mis-assembling.
        if self.state.needs_got_for_addr(name) || name.contains('@') {
            return None;
        }
        Some(format!("{}(%rip)", name))
    }

    /// Emit a width-exact UNALIGNED load of a proven plain `GlobalAddr`
    /// directly into the mask-compare's first-operand register.  Without
    /// this, `simd_load_arg_to` materialises the address into `%rax` first
    /// (`leaq A(%rip),%rax; movdqu (%rax),%xmm0`), which is one instruction
    /// more than GCC 16.2 / Clang 23.1.5.  Returns `false` WITHOUT emitting
    /// anything when the operand is not a proven plain global address, so
    /// the ordinary loader stays the fallback for every other shape.
    ///
    /// The mnemonic is chosen from the TARGET REGISTER, never from the
    /// opcode: a 512-bit operand must use `vmovdqu64` (64-byte access), a
    /// 256-bit one `vmovdqu`, a 128-bit one the SSE2 `movdqu`.  Loading a
    /// 64-byte value through a 16-byte mnemonic would silently truncate.
    /// The load overwrites the register's physical bank, so every other
    /// value's claim on it is evicted (the stale-claim contract).
    fn emit_mask_cmp_global_load(&mut self, arg: &Operand, reg: &'static str) -> bool {
        let Some(mem) = self.mask_cmp_global_mem(arg) else {
            return false;
        };
        let mnemonic = if reg.starts_with("zmm") {
            "vmovdqu64"
        } else if reg.starts_with("ymm") {
            "vmovdqu"
        } else {
            self.xmm_move(false)
        };
        self.state
            .emit_fmt(format_args!("    {} {}, %{}", mnemonic, mem, reg));
        self.state.vec_evict_bank(reg);
        true
    }

    /// The second source of a 512-bit `vpcmp*` as the operand the
    /// instruction reads it from: the register it is in, or its 64 bytes.
    ///
    /// The second source is the instruction's register-or-memory operand
    /// and EVEX asks no alignment of it, so a value that is in no register
    /// is compared where it is: `vpcmpd $1, (%rdx), %zmm0, %k1` is one
    /// instruction and one fused micro-operation where the load into
    /// `%zmm1` and the compare were two of each (GCC 16.2 and Clang 23.1.5
    /// both write the memory form). A value a register already holds is
    /// read there, without the copy to `%zmm1` the loader made.
    ///
    /// The order is the loader's (`evex_load_arg_to`), with the global in
    /// front of the memory it is a case of: the home, the symbol, a claim
    /// at this width, the memory the value's address can be named as, the
    /// address through `%rax`. The same 64 bytes are read at the same
    /// place in the instruction stream, so nothing faults that did not;
    /// and no register is written, so no claim is evicted and the upper
    /// halves of `%ymm0..15` stay as clean as they were.
    ///
    /// The 256- and 128-bit forms keep the loader: their operands have
    /// more representations than a pointer (a deferred load, a value
    /// assigned to a vector register), and each is the loader's to read.
    fn mask_cmp_source_512(&mut self, arg: &Operand) -> String {
        if let Some(home) = self.zmm_home_of(arg) {
            return format!("%{home}");
        }
        if let Some(memory) = self.mask_cmp_global_mem(arg) {
            return memory;
        }
        if let Operand::Value(value) = arg {
            if let Some(held) = self.state.vec_live_zmm(value.0) {
                return format!("%{held}");
            }
            if let Some(memory) = self.value_ptr_mem_operand(value.0) {
                return memory;
            }
        }
        self.operand_to_reg(arg, "rax");
        "(%rax)".to_string()
    }

    /// Narrowest `kmov*` for a `vpcmp*` result, chosen from the LANE COUNT.
    ///
    /// An EVEX mask write leaves the destination k register's bits above KL
    /// zero, so a 4-byte VEX `kmovw` (KL <= 16) or `kmovd` (KL <= 32) returns
    /// the bit-identical 64-bit integer that the 5-byte EVEX `kmovq %k1,
    /// %rax` returns.  The x86-64 ISA zero-extends every 32-bit GPR write, so
    /// `%eax` already holds the full result in `%rax` for `store_rax_to`.
    /// The zeroing assumption is not taken on faith: all 485 cases agree with
    /// GCC 16.2 (`kmovq`) and Clang 23.1.5 (narrow forms), and GDB 18.1 shows
    /// identical `rax` for the 512/32 `kmovw` and 256/8 `kmovd` cases.
    ///
    /// GCC 16.2 always emits `kmovq`; Clang 23.1.5 emits the narrow forms but
    /// then adds a redundant `movzbl %al,%eax` in the 48 eight-lane cases
    /// (measured: LCCC 896 instructions / 0 scalar extensions vs Clang 944 / 48).
    /// `kmovb` is deliberately NOT used even for 8 lanes: it is AVX512DQ,
    /// while `vpcmpb` needs only AVX512F+BW+VL.  `kmovw` is AVX512F and has
    /// the same 4-byte VEX encoding as `kmovb`, so it is byte-optimal without
    /// widening the ISA contract.  An EVEX mask write already zeroes k above
    /// KL, so reading 16 bits for an 8-lane mask is bit-identical.
    /// On the 192 runtime compare functions this removes 176 bytes of EVEX
    /// prefix: LCCC 5312 -> 5136 bytes vs GCC 5308 / Clang 5208 (-3.2% / -1.4%).
    /// Unknown mnemonics or a missing width fail CLOSED to `kmovq`.
    fn mask_compare_kmov(inst: &str, vector_bytes: usize) -> (&'static str, &'static str) {
        let elem_bits = match inst {
            "vpcmpub" | "vpcmpb" => 8,
            "vpcmpuw" | "vpcmpw" => 16,
            "vpcmpud" | "vpcmpd" => 32,
            "vpcmpuq" | "vpcmpq" => 64,
            _ => return ("kmovq", "rax"),
        };
        // 8 * bytes / bits: all callers pass 16/32/64, so this cannot divide
        // by zero (elem_bits is a non-zero literal) and cannot overflow.
        let lanes = (vector_bytes * 8) / elem_bits;
        if lanes <= 16 {
            ("kmovw", "eax")
        } else if lanes <= 32 {
            ("kmovd", "eax")
        } else {
            ("kmovq", "rax")
        }
    }

    /// Immediate value of an operand (for $imm forms).
    fn simd_imm(&self, arg: &Operand) -> i64 {
        self.operand_to_imm_i64(arg)
    }

    /// 512-bit binary op: `inst src2, src1, dst` (AT&T), with memory-operand
    /// folding for args[0] (commutative) or args[1] (non-commutative).
    fn emit_evex_binary_512(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        commutative: bool,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if self.zmm_home_among(Some(dest_ptr), args, 2) {
            // One instruction when everything is in a register:
            // `inst b, a, dst`, with `b` the register-or-memory operand.
            // A commutative operation swaps the two when only `a` could
            // be the memory operand.
            let swap = commutative
                && self.zmm_home_of(&args[0]).is_none()
                && self.zmm_home_of(&args[1]).is_some();
            let (first, second) = if swap { (1, 0) } else { (0, 1) };
            let a = self.zmm_source(&args[first], "zmm0");
            let b = self.zmm_source_rm(&args[second], "zmm1");
            let target = self.zmm_target(dest_ptr);
            self.state
                .emit_fmt(format_args!("    {} {}, %{}, %{}", inst, b, a, target));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        let m0 = self.evex_arg_mem(&args[0]);
        let m1 = self.evex_arg_mem(&args[1]);
        match (m0, m1) {
            (Some(m0), _) if commutative => {
                self.evex_load_arg_to(&args[1], "zmm1");
                self.state
                    .emit_fmt(format_args!("    {} {}, %zmm1, %zmm0", inst, m0));
            }
            (Some(m0), Some(m1)) => {
                self.state
                    .emit_fmt(format_args!("    vmovdqu64 {}, %zmm0", m0));
                self.state
                    .emit_fmt(format_args!("    {} {}, %zmm0, %zmm0", inst, m1));
            }
            (Some(m0), None) => {
                // NON-commutative: dst = a op b — a (m0) is vvvv, b must be r/m.
                self.state
                    .emit_fmt(format_args!("    vmovdqu64 {}, %zmm0", m0));
                self.evex_load_arg_to(&args[1], "zmm1");
                self.state
                    .emit_fmt(format_args!("    {} %zmm1, %zmm0, %zmm0", inst));
            }
            (None, Some(m1)) => {
                self.evex_load_arg(&args[0]);
                self.state
                    .emit_fmt(format_args!("    {} {}, %zmm0, %zmm0", inst, m1));
            }
            (None, None) => {
                self.evex_load_arg(&args[0]);
                self.evex_load_arg_to(&args[1], "zmm1");
                self.state
                    .emit_fmt(format_args!("    {} %zmm1, %zmm0, %zmm0", inst));
            }
        }
        self.evex_store_dest(dest_ptr);
    }

    /// 512-bit unary op: `inst src, dst`.
    fn emit_evex_unary_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if self.zmm_home_among(Some(dest_ptr), args, 1) {
            let a = self.zmm_source_rm(&args[0], "zmm0");
            let target = self.zmm_target(dest_ptr);
            self.state
                .emit_fmt(format_args!("    {} {}, %{}", inst, a, target));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        if let Some(m) = self.evex_arg_mem(&args[0]) {
            self.state
                .emit_fmt(format_args!("    {} {}, %zmm0", inst, m));
        } else {
            self.evex_load_arg(&args[0]);
            self.state
                .emit_fmt(format_args!("    {} %zmm0, %zmm0", inst));
        }
        self.evex_store_dest(dest_ptr);
    }

    /// 512-bit sign or zero extension: `inst %src, %zmm0`, where `src` is
    /// the register of the source's own width -- the half of the destination
    /// for a doubling (`vpmovsxbw %ymm0, %zmm0`), an XMM register for a
    /// quadrupling or more (`vpmovsxbq %xmm0, %zmm0`).
    ///
    /// The source is loaded at that width. It went through
    /// `emit_evex_unary_512`, which loaded 64 bytes from the slot of a 32-
    /// or 16-byte value (a read of up to 48 bytes past the object) and wrote
    /// `vpmovsxbw %zmm0, %zmm0`: no instruction, GNU as refuses it ("operand
    /// size mismatch"), and so does this crate's assembler since it checks
    /// operand widths.
    fn emit_evex_widen_512(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        src: &'static str,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let target = self.zmm_target(dest_ptr);
        if let Some(m) = self.evex_arg_mem(&args[0]) {
            self.state
                .emit_fmt(format_args!("    {} {}, %{}", inst, m, target));
        } else {
            self.simd_load_arg_to(&args[0], src);
            self.state
                .emit_fmt(format_args!("    {} %{}, %{}", inst, src, target));
        }
        self.zmm_commit(dest_ptr, target);
    }

    /// 512-bit element shift by a count: `inst $count, src, %zmm0` for a
    /// constant, `inst %xmm1, %zmm0, %zmm0` for a count of the running
    /// program.
    ///
    /// The instruction saturates: a count past the lane clears the lane, or
    /// fills it with the sign. The immediate is one byte, so a constant past
    /// 255 is written as 255 (`packed_shift_immediate`): it went out as
    /// `vpsrad $256, %zmm0, %zmm0`, which no assembler takes. A runtime count
    /// is the 32-bit value GCC's `unsigned int` parameter is; `vmovd` clears
    /// the rest of the 64 bits the instruction reads.
    fn emit_evex_shift_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        if self.zmm_home_among(Some(dest_ptr), args, 1) {
            self.flush_pending_vec_store_impl();
            self.state.invalidate_vec_peephole();
            if matches!(args[1], Operand::Const(_)) {
                let count =
                    crate::backend::x86_common::packed_shift_immediate(self.simd_imm(&args[1]));
                let a = self.zmm_source_rm(&args[0], "zmm0");
                let target = self.zmm_target(dest_ptr);
                self.state
                    .emit_fmt(format_args!("    {} ${}, {}, %{}", inst, count, a, target));
                self.zmm_commit(dest_ptr, target);
            } else {
                let a = self.zmm_source(&args[0], "zmm0");
                self.operand_to_reg(&args[1], "rax");
                self.state.vec_evict_bank_except("xmm1", u32::MAX);
                self.state.emit("    vmovd %eax, %xmm1");
                let target = self.zmm_target(dest_ptr);
                self.state
                    .emit_fmt(format_args!("    {} %xmm1, %{}, %{}", inst, a, target));
                self.zmm_commit(dest_ptr, target);
            }
            return;
        }
        if matches!(args[1], Operand::Const(_)) {
            self.flush_pending_vec_store_impl();
            self.state.invalidate_vec_peephole();
            let count = crate::backend::x86_common::packed_shift_immediate(self.simd_imm(&args[1]));
            if let Some(m) = self.evex_arg_mem(&args[0]) {
                self.state
                    .emit_fmt(format_args!("    {} ${}, {}, %zmm0", inst, count, m));
            } else {
                self.evex_load_arg(&args[0]);
                self.state
                    .emit_fmt(format_args!("    {} ${}, %zmm0, %zmm0", inst, count));
            }
            self.evex_store_dest(dest_ptr);
            return;
        }
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.evex_load_arg(&args[0]);
        self.operand_to_reg(&args[1], "rax");
        self.state.vec_evict_bank_except("xmm1", u32::MAX);
        self.state.emit("    vmovd %eax, %xmm1");
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %zmm0, %zmm0", inst));
        self.evex_store_dest(dest_ptr);
    }

    /// 512-bit op with immediate: `inst $imm, src, dst` (shifts/shuffles).
    fn emit_evex_imm_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let imm = self.simd_imm(&args[1]);
        if self.zmm_home_among(Some(dest_ptr), args, 1) {
            let a = self.zmm_source_rm(&args[0], "zmm0");
            let target = self.zmm_target(dest_ptr);
            self.state
                .emit_fmt(format_args!("    {} ${}, {}, %{}", inst, imm, a, target));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        if let Some(m) = self.evex_arg_mem(&args[0]) {
            self.state
                .emit_fmt(format_args!("    {} ${}, {}, %zmm0", inst, imm, m));
        } else {
            self.evex_load_arg(&args[0]);
            self.state
                .emit_fmt(format_args!("    {} ${}, %zmm0, %zmm0", inst, imm));
        }
        self.evex_store_dest(dest_ptr);
    }

    /// 3-source op with immediate, operands (a, b, imm):
    /// `inst $imm, %B, %A, %A` (a = dest AND vvvv, b in the r/m field).
    /// (vpalignr, vpclmulqdq, vinserti*, vpshld*/vpshrd*)
    fn emit_evex_3src_imm_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let imm = self.simd_imm(&args[2]);
        if self.zmm_home_among(Some(dest_ptr), args, 2) {
            // The EVEX form has its own destination: `inst $imm, b, a, dst`.
            let a = self.zmm_source(&args[0], "zmm0");
            let b = self.zmm_source_rm(&args[1], "zmm1");
            let target = self.zmm_target(dest_ptr);
            self.state.emit_fmt(format_args!(
                "    {} ${}, {}, %{}, %{}",
                inst, imm, b, a, target
            ));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        self.evex_load_arg_to(&args[1], "zmm1"); // b (r/m)
        self.evex_load_arg_to(&args[0], "zmm0"); // a (vvvv + dest)
        self.state
            .emit_fmt(format_args!("    {} ${}, %zmm1, %zmm0, %zmm0", inst, imm));
        self.evex_store_dest(dest_ptr);
    }

    /// 4-source ternary op with immediate, operands (a, b, c, imm):
    /// `vpternlogd $imm, %C, %B, %A` — dst = f(a, b, c) (all three are sources).
    fn emit_evex_ternary_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let imm = self.simd_imm(&args[3]);
        if self.zmm_home_among(Some(dest_ptr), args, 3) {
            // `a` is source and destination. The other two are resolved
            // first: `a` may be loaded into the home, and no load of theirs
            // may follow that.
            let b = self.zmm_source(&args[1], "zmm2");
            let c = self.zmm_source_rm(&args[2], "zmm1");
            let target = self.zmm_tied_target(dest_ptr, &args[0], &[&args[1], &args[2]]);
            self.state.emit_fmt(format_args!(
                "    {} ${}, {}, %{}, %{}",
                inst, imm, c, b, target
            ));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        self.evex_load_arg_to(&args[2], "zmm1"); // c (r/m)
        self.evex_load_arg_to(&args[1], "zmm2"); // b (vvvv)
        self.evex_load_arg_to(&args[0], "zmm0"); // a (dest)
        self.state
            .emit_fmt(format_args!("    {} ${}, %zmm1, %zmm2, %zmm0", inst, imm));
        self.evex_store_dest(dest_ptr);
    }

    /// Width-aware ternary (AVX-512VL 128/256-bit).
    fn emit_evex_ternary_w(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        width: usize,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let (r0, r1, r2) = match width {
            32 => ("ymm0", "ymm1", "ymm2"),
            16 => ("xmm0", "xmm1", "xmm2"),
            _ => ("zmm0", "zmm1", "zmm2"),
        };
        let imm = self.simd_imm(&args[3]);
        self.simd_load_arg_to(&args[2], r1); // c (r/m)
        self.simd_load_arg_to(&args[1], r2); // b (vvvv)
        self.simd_load_arg_to(&args[0], r0); // a (dest)
        self.state.emit_fmt(format_args!(
            "    {} ${}, %{}, %{}, %{}",
            inst, imm, r1, r2, r0
        ));
        self.state.vec_claim_live_reg(dest_ptr.0, r0);
        let m = reg_width_move(r0);
        if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
            self.state
                .emit_fmt(format_args!("    {} %{}, {}", m, r0, mem));
        } else {
            self.value_to_reg(dest_ptr, "rax");
            self.state
                .emit_fmt(format_args!("    {} %{}, (%rax)", m, r0));
        }
    }

    /// 512-bit insert with immediate: operands (a, b, imm); a = vvvv,
    /// b = the (possibly narrower) inserted vector in the r/m field.
    fn emit_evex_insert_512(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        src_reg: &'static str,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let imm = self.simd_imm(&args[2]);
        self.simd_load_arg_to(&args[1], src_reg); // b (inserted, r/m)
        let base = self.zmm_source(&args[0], "zmm0");
        let target = self.zmm_target(dest_ptr);
        self.state.emit_fmt(format_args!(
            "    {} ${}, %{}, %{}, %{}",
            inst, imm, src_reg, base, target
        ));
        self.zmm_commit(dest_ptr, target);
    }

    /// Width-aware 3-source op with immediate for TernaryLogic256/128.
    fn emit_evex_3src_imm_w(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        width: usize,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let (r0, r1) = match width {
            32 => ("ymm0", "ymm1"),
            16 => ("xmm0", "xmm1"),
            _ => ("zmm0", "zmm1"),
        };
        let imm = self.simd_imm(&args[2]);
        self.simd_load_arg_to(&args[1], r1);
        self.simd_load_arg_to(&args[0], r0);
        self.state.emit_fmt(format_args!(
            "    {} ${}, %{}, %{}, %{}",
            inst, imm, r1, r0, r0
        ));
        self.state.vec_claim_live_reg(dest_ptr.0, r0);
        if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
            self.state
                .emit_fmt(format_args!("    {} %{}, {}", reg_width_move(r0), r0, mem));
        } else {
            self.value_to_reg(dest_ptr, "rax");
            self.state
                .emit_fmt(format_args!("    {} %{}, (%rax)", reg_width_move(r0), r0));
        }
    }

    /// 512-bit FP binary with memory folding (non-commutative order preserved).
    fn emit_evex_fp_binary_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.emit_evex_binary_512(dest_ptr, args, inst, false);
    }

    /// Ops dispatched through `emit_avx_fp_256_op`: every arm writes its
    /// destination through `avx_store_dest*` or `sse_store_dest`, so the
    /// register-result form (`dest: Some, dest_ptr: None`) is self-contained.
    fn is_avx_fp_256_op(op: &IntrinsicOp) -> bool {
        use IntrinsicOp::*;
        matches!(
            op,
            DivPs256
                | MinPs256
                | MaxPs256
                | SqrtPs256
                | DivPd256
                | MinPd256
                | MaxPd256
                | SqrtPd256
                | CmpPs256
                | CmpPd256
                | ShufPs256
                | ShufPd256
                | UnpcklPs256
                | UnpckhPs256
                | UnpcklPd256
                | UnpckhPd256
                | HaddPs256
                | HsubPs256
                | AddsubPs256
                | RoundPs256
                | RoundPd256
                | BlendPs256
                | BlendPd256
                | BlendvPs256
                | BlendvPd256
                | VpermilPs256
                | VpermilPd256
                | Vperm2f128
                | Vinsertf128
                | Vextractf128
                | AddsubPd256
                | DpPs256
                | RcpPs256
                | RsqrtPs256
                | VpermilvarPs128
                | VpermilvarPd128
                | Vbroadcastss
                | Vbroadcastsd
                | CvtPs2Ep32_256
                | CvtEp32ToPs256
                | CvttPs2Ep32_256
                | CvtPs2Pd256
                | CvtPh2Ps256
                | CvtPs2Ph256
                | CvtPd2Ps256
                | CvtPd2Ep32_256
                | CvtEp32ToPd256
                | CvttPd2Ep32_256
                | VpermilvarPs256
                | VpermilvarPd256
                | FmaPs132v256
                | FmaPs213v256
                | FmaPs231v256
                | FmaPd132v256
                | FmaPd213v256
                | FmaPd231v256
                | FmsubPs132v256
                | FnmaddPs132v256
                | FnmsubPs132v256
                | FmaddsubPs132v256
                | FmsubaddPs132v256
                | FmsubPd132v256
                | FnmaddPd132v256
                | FnmsubPd132v256
                | FmaddsubPd132v256
                | FmsubaddPd132v256
        )
    }

    /// Dispatch for all generic-SIMD IntrinsicOps (512-bit + new FP ops).
    /// Returns true if the op was handled here.
    pub(super) fn emit_simd_op(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) -> bool {
        use IntrinsicOp::*;
        let dptr = match dest_ptr {
            Some(dp) => dp,
            None => {
                // Scalar-result ops use `dest` (lowering already produced the
                // real operands: dummy/imm dropped, imm re-appended last).
                if self.emit_simd_scalar(dest, op, args) {
                    return true;
                }
                // Value-result `movss`/`movsd` merge (`_mm_set_ss(x)` and
                // `_mm_move_ss` once `vec_ssa` has dropped the memory result).
                if let Some(d) = dest {
                    if matches!(op, Movss128 | Movsd128) {
                        self.emit_movs_merge_128(d, args, op);
                        return true;
                    }
                }
                // `{x, 0, 0, 0}` from the scalar lowering (`_mm_set_ss`). A dead
                // result has no home and nothing to emit.
                if matches!(op, SetLane0F32x4) {
                    if let Some(d) = dest {
                        self.emit_set_lane0_f32x4(d, args);
                    }
                    return true;
                }
                // Register-result 256-bit FP/FMA/convert ops (after `vec_ssa`
                // or `vector_temp_promotion` drops `dest_ptr`): emit directly
                // into `dest`'s YMM/XMM home or protected slot.
                if let Some(d) = dest {
                    if Self::is_avx_fp_256_op(op) {
                        if self
                            .state
                            .value_use_counts
                            .get(d.0 as usize)
                            .copied()
                            .unwrap_or(0)
                            == 0
                        {
                            if std::env::var_os("CCC_DEBUG_SIMD").is_some() {
                                lccc::cli::stderr_line(format_args!(
                                    "[SIMD] skipping dead dest {} op {:?}",
                                    d.0, op
                                ));
                            }
                            return true;
                        }
                        self.emit_avx_fp_256_op(d, op, args);
                        return true;
                    }
                }
                // AVX1/AVX2 masked-memory loads are ordinary value results
                // (`dest: Some(v), dest_ptr: None`): route them here so the
                // main match's `dptr` precondition is never involved.  Same
                // dead-dest rule as the register-result family above — a
                // zero-use result is dead code and must not ICE
                // `avx_store_dest`'s location-less fallback.
                if matches!(
                    op,
                    MaskLoadPs128
                        | MaskLoadPd128
                        | MaskLoadD128
                        | MaskLoadQ128
                        | MaskLoadPs256
                        | MaskLoadPd256
                        | MaskLoadD256
                        | MaskLoadQ256
                        | SelMaskLoadPs256
                        | SelMaskLoadPd256
                        | SelMaskLoadD256
                        | SelMaskLoadQ256
                ) {
                    // Masked memory ops route through `emit_avx_maskmov`
                    // (`intrinsics.rs` matches `op.vmaskmov_form()` first);
                    // reaching this arm would mean that route broke.
                    return false;
                }
                return false;
            }
        };
        // Dead-dest skip: a vector intrinsic whose result has no uses is
        // dead code (every op reachable here is a pure computation or a
        // load from ordinary memory — volatile accesses never arrive as
        // vector intrinsics with dead dests). Emitting it would only risk
        // ICEs on location-less destinations (a dead value has neither a
        // register home nor a slot; avx_store_dest's fallback path panics
        // there). A dead value must never ICE codegen.
        if self
            .state
            .value_use_counts
            .get(dptr.0 as usize)
            .copied()
            .unwrap_or(0)
            == 0
        {
            if std::env::var_os("CCC_DEBUG_SIMD").is_some() {
                lccc::cli::stderr_line(format_args!(
                    "[SIMD] skipping dead dest {} op {:?}",
                    dptr.0, op
                ));
            }
            return true;
        }
        match op {
            // ---- 512-bit packed integer binary ----
            TernaryLogic256 => {
                self.emit_evex_ternary_w(dptr, args, "vpternlogd", 32);
                true
            }
            TernaryLogic128 => {
                self.emit_evex_ternary_w(dptr, args, "vpternlogd", 16);
                true
            }
            // ---- sign/zero extension (unary, src narrower than dst) ----
            Pmovzxbw512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovzxbw", "ymm0");
                true
            }
            Pmovzxbd512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovzxbd", "xmm0");
                true
            }
            Pmovzxbq512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovzxbq", "xmm0");
                true
            }
            Pmovzxwd512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovzxwd", "ymm0");
                true
            }
            Pmovzxwq512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovzxwq", "xmm0");
                true
            }
            Pmovzxdq512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovzxdq", "ymm0");
                true
            }
            Pmovsxbw512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovsxbw", "ymm0");
                true
            }
            Pmovsxbd512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovsxbd", "xmm0");
                true
            }
            Pmovsxbq512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovsxbq", "xmm0");
                true
            }
            Pmovsxwd512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovsxwd", "ymm0");
                true
            }
            Pmovsxwq512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovsxwq", "xmm0");
                true
            }
            Pmovsxdq512 => {
                self.emit_evex_widen_512(dptr, args, "vpmovsxdq", "ymm0");
                true
            }
            // ---- insert/extract ----
            InsertI32x4 => {
                self.emit_evex_insert_512(dptr, args, "vinserti32x4", "xmm1");
                true
            }
            InsertI64x2 => {
                self.emit_evex_insert_512(dptr, args, "vinserti64x2", "xmm1");
                true
            }
            InsertI32x8 => {
                self.emit_evex_insert_512(dptr, args, "vinserti32x8", "ymm1");
                true
            }
            InsertI64x4 => {
                self.emit_evex_insert_512(dptr, args, "vinserti64x4", "ymm1");
                true
            }
            ExtractI32x4 => {
                self.emit_evex_extract_512(dptr, args, "vextracti32x4", "xmm0");
                true
            }
            ExtractI64x2 => {
                self.emit_evex_extract_512(dptr, args, "vextracti64x2", "xmm0");
                true
            }
            ExtractI32x8 => {
                self.emit_evex_extract_512(dptr, args, "vextracti32x8", "ymm0");
                true
            }
            ExtractI64x4 => {
                self.emit_evex_extract_512(dptr, args, "vextracti64x4", "ymm0");
                true
            }
            // ---- permutes ----
            PermutexvarEp32 => {
                self.emit_evex_binary_512(dptr, args, "vpermd", false);
                true
            }
            PermutexvarEp64 => {
                self.emit_evex_binary_512(dptr, args, "vpermq", false);
                true
            }
            // ---- broadcasts ----
            BroadcastI32x4 => {
                self.emit_evex_mem_broadcast_512(dptr, args, "vbroadcasti32x4");
                true
            }
            BroadcastI64x2 => {
                self.emit_evex_mem_broadcast_512(dptr, args, "vbroadcasti64x2");
                true
            }
            BroadcastI32x8 => {
                self.emit_evex_mem_broadcast_512(dptr, args, "vbroadcasti32x8");
                true
            }
            BroadcastI64x4 => {
                self.emit_evex_mem_broadcast_512(dptr, args, "vbroadcasti64x4");
                true
            }
            SetEpi8_512 => {
                self.emit_evex_gpr_broadcast_512(dptr, args, "vpbroadcastb");
                true
            }
            SetEpi16_512 => {
                self.emit_evex_gpr_broadcast_512(dptr, args, "vpbroadcastw");
                true
            }
            SetEpi32_512 => {
                self.emit_evex_gpr_broadcast_512(dptr, args, "vpbroadcastd");
                true
            }
            SetEpi64x512 => {
                self.emit_evex_gpr_broadcast_512(dptr, args, "vpbroadcastq");
                true
            }
            // ---- casts ----
            Zext128to512 => {
                self.emit_zext128_512(dptr, args);
                true
            }
            Cast512to256 => {
                self.emit_cast512_256(dptr, args);
                true
            }
            Cast128to512 => {
                self.emit_cast_to512(dptr, args, "xmm0");
                true
            }
            Cast256to512 => {
                self.emit_cast_to512(dptr, args, "ymm0");
                true
            }
            // ---- loads/stores ----
            Loadu512 => {
                self.emit_evex_load_512(dptr, args);
                true
            }
            Loadu256Raw => {
                // Raw-pointer load: NO avx_load_arg heuristics.  Every one of
                // those shortcuts interprets the operand as a vector VALUE
                // (deferred store, register home, direct slot); applying them
                // to an ADDRESS reads the pointer variable's 8-byte home as
                // 32 bytes.  One VEX load + one exact-width store is both
                // minimal and provably equivalent to an all-on EVEX load.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.operand_to_reg(&args[0], "rax");
                self.state.emit("    vmovdqu (%rax), %ymm0");
                self.avx_store_dest(dptr);
                true
            }
            Setzero512 => {
                // One EVEX instruction zeroes all 64 bytes with NO memory
                // operand, so an all-off masked load/store can be rewritten
                // without introducing a fault the original did not have.
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                let target = self.zmm_target(dptr);
                self.state
                    .emit_fmt(format_args!("    vpxorq %{target}, %{target}, %{target}"));
                self.zmm_commit(dptr, target);
                true
            }
            Storeu512 => {
                self.emit_evex_store_512(dest_ptr, args);
                true
            }
            // ---- masked ops (vector results) ----
            MaskzLoaduEpi8_512 => {
                self.emit_maskz_load(dptr, args, "zmm0");
                true
            }
            MaskzLoaduEpi8_256 => {
                self.emit_maskz_load(dptr, args, "ymm0");
                true
            }
            MaskzLoaduEpi8_128 => {
                self.emit_maskz_load(dptr, args, "xmm0");
                true
            }
            MaskLoaduEpi8_512 => {
                self.emit_mask_load(dptr, args, "zmm0");
                true
            }
            MaskLoaduEpi8_256 => {
                self.emit_mask_load(dptr, args, "ymm0");
                true
            }
            MaskLoaduEpi8_128 => {
                self.emit_mask_load(dptr, args, "xmm0");
                true
            }
            MaskStoreuEpi8_512 => {
                self.emit_mask_store(dest_ptr, args, "zmm0");
                true
            }
            MaskStoreuEpi8_256 => {
                self.emit_mask_store(dest_ptr, args, "ymm0");
                true
            }
            MaskStoreuEpi8_128 => {
                self.emit_mask_store(dest_ptr, args, "xmm0");
                true
            }
            // ---- AVX1/AVX2 masked memory (`vmaskmov*`/`vpmaskmov*`) ----
            // The map vectorizer's guarded-store widening.  Masked loads are
            // value results (`dest: Some(v), dest_ptr: None`) and are routed
            // in the value-result path above; a load reaching THIS match
            // with `dest_ptr: Some` is a contract violation and falls
            // through to the loud "unhandled" diagnostic rather than
            // silently treating the address as the destination.
            MaskzMaddubsEpi16_512 => {
                self.emit_maskz_maddubs_512(dptr, args);
                true
            }
            MaskzSet1Epi16_512 => {
                self.emit_maskz_set1_512(dptr, args, "vpbroadcastw");
                true
            }
            MaskzSet1Epi32_512 => {
                self.emit_maskz_set1_512(dptr, args, "vpbroadcastd");
                true
            }
            MaskzSet1Epi64x512 => {
                self.emit_maskz_set1_512(dptr, args, "vpbroadcastq");
                true
            }
            MaskzInsertI64x2 => {
                self.emit_maskz_insert_512(dptr, args, "vinserti64x2");
                true
            }
            MaskzInsertI32x4 => {
                self.emit_maskz_insert_512(dptr, args, "vinserti32x4");
                true
            }
            MaskzExtractI32x4 => {
                self.emit_maskz_extract(dptr, args, "vextracti32x4", "xmm0");
                true
            }
            MaskzExtractI64x4 => {
                self.emit_maskz_extract(dptr, args, "vextracti64x4", "ymm0");
                true
            }
            MaskzExtractI64x2 => {
                self.emit_maskz_extract(dptr, args, "vextracti64x2", "xmm0");
                true
            }
            MaskzShuffleEpi8_128 => {
                self.emit_maskz_shuffle_epi8_128(dptr, args, true);
                true
            }
            MaskShuffleEpi8_128 => {
                self.emit_maskz_shuffle_epi8_128(dptr, args, false);
                true
            }
            // ---- VNNI (3-input: dst += a*b) ----
            Vpdpbusd512 => {
                self.emit_evex_vpdpbusd_512(dptr, args, "vpdpbusd");
                true
            }
            Vpdpbusds512 => {
                self.emit_evex_vpdpbusd_512(dptr, args, "vpdpbusds");
                true
            }
            // ---- 512-bit FP ----
            AddPs512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vaddps");
                true
            }
            SubPs512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vsubps");
                true
            }
            MulPs512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vmulps");
                true
            }
            DivPs512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vdivps");
                true
            }
            MinPs512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vminps");
                true
            }
            MaxPs512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vmaxps");
                true
            }
            AddPd512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vaddpd");
                true
            }
            SubPd512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vsubpd");
                true
            }
            MulPd512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vmulpd");
                true
            }
            DivPd512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vdivpd");
                true
            }
            MinPd512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vminpd");
                true
            }
            MaxPd512 => {
                self.emit_evex_fp_binary_512(dptr, args, "vmaxpd");
                true
            }
            SqrtPs512 => {
                self.emit_evex_unary_512(dptr, args, "vsqrtps");
                true
            }
            SqrtPd512 => {
                self.emit_evex_unary_512(dptr, args, "vsqrtpd");
                true
            }
            CvtPs2Pd512 => {
                self.emit_evex_convert_512(dptr, args, "vcvtps2pd", "ymm0", "zmm0");
                true
            }
            CvtPd2Ps512 => {
                self.emit_evex_convert_512(dptr, args, "vcvtpd2ps", "zmm0", "ymm0");
                true
            }
            CvtEp32_2Ps512 => {
                self.emit_evex_unary_512(dptr, args, "vcvtdq2ps");
                true
            }
            CvtPs2Ep32_512 => {
                self.emit_evex_unary_512(dptr, args, "vcvtps2dq");
                true
            }
            CvttPs2Ep32_512 => {
                self.emit_evex_unary_512(dptr, args, "vcvttps2dq");
                true
            }
            CvtEp32_2Pd512 => {
                self.emit_evex_convert_512(dptr, args, "vcvtdq2pd", "ymm0", "zmm0");
                true
            }
            CvtPd2Ep32_512 => {
                self.emit_evex_convert_512(dptr, args, "vcvtpd2dq", "zmm0", "ymm0");
                true
            }
            CvttPd2Ep32_512 => {
                self.emit_evex_convert_512(dptr, args, "vcvttpd2dq", "zmm0", "ymm0");
                true
            }
            FmaPs132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmadd132ps");
                true
            }
            FmaPs213v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmadd213ps");
                true
            }
            FmaPs231v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmadd231ps");
                true
            }
            FmaPd132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmadd132pd");
                true
            }
            FmaPd213v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmadd213pd");
                true
            }
            FmaPd231v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmadd231pd");
                true
            }
            // The rest of the FMA3 family.  Each is ONE instruction with a
            // single rounding of the product; spelling them as `mul` plus
            // `add`/`sub` in the header (as `_mm256_fmsub_ps` used to be)
            // changes the result in the last bit.
            FmsubPs132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmsub132ps");
                true
            }
            FnmaddPs132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfnmadd132ps");
                true
            }
            FnmsubPs132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfnmsub132ps");
                true
            }
            FmaddsubPs132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmaddsub132ps");
                true
            }
            FmsubaddPs132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmsubadd132ps");
                true
            }
            FmsubPd132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmsub132pd");
                true
            }
            FnmaddPd132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfnmadd132pd");
                true
            }
            FnmsubPd132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfnmsub132pd");
                true
            }
            FmaddsubPd132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmaddsub132pd");
                true
            }
            FmsubaddPd132v512 => {
                self.emit_evex_fma_512(dptr, args, "vfmsubadd132pd");
                true
            }
            // ---- 128/256-bit FP (via VEX, mirroring the 256-bit AVX pattern) ----
            DivPs128 | MinPs128 | MaxPs128 | AndPs128 | AndnPs128 | OrPs128 | XorPs128
            | AddSs128 | SubSs128 | MulSs128 | DivSs128 | MinSs128 | MaxSs128 | DivPd128
            | MinPd128 | MaxPd128 | AndPd128 | AndnPd128 | OrPd128 | XorPd128 | AddSd128
            | SubSd128 | MulSd128 | DivSd128 | MinSd128 | MaxSd128 | SqrtSd128 => {
                let (inst, is_ps) = match op {
                    DivPs128 => ("divps", true),
                    MinPs128 => ("minps", true),
                    MaxPs128 => ("maxps", true),
                    AndPs128 => ("andps", true),
                    AndnPs128 => ("andnps", true),
                    OrPs128 => ("orps", true),
                    XorPs128 => ("xorps", true),
                    AddSs128 => ("addss", true),
                    SubSs128 => ("subss", true),
                    MulSs128 => ("mulss", true),
                    DivSs128 => ("divss", true),
                    MinSs128 => ("minss", true),
                    MaxSs128 => ("maxss", true),
                    DivPd128 => ("divpd", false),
                    MinPd128 => ("minpd", false),
                    MaxPd128 => ("maxpd", false),
                    AndPd128 => ("andpd", false),
                    AndnPd128 => ("andnpd", false),
                    OrPd128 => ("orpd", false),
                    XorPd128 => ("xorpd", false),
                    AddSd128 => ("addsd", false),
                    SubSd128 => ("subsd", false),
                    MulSd128 => ("mulsd", false),
                    DivSd128 => ("divsd", false),
                    MinSd128 => ("minsd", false),
                    MaxSd128 => ("maxsd", false),
                    SqrtSd128 => ("sqrtsd", false),
                    _ => unreachable!(),
                };
                self.emit_sse_fp_128(dptr, args, inst, is_ps);
                true
            }
            SqrtPs128 | RcpPs128 | RsqrtPs128 | SqrtSs128 | RcpSs128 | RsqrtSs128 | SqrtPd128 => {
                // unary: these belong to emit_sse_fp_128_op
                self.emit_sse_fp_128_op(dptr, op, args);
                true
            }
            CmpPs128 | CmpPd128 | ShufPs128 | ShufPd128 | UnpcklPs128 | UnpckhPs128
            | UnpcklPd128 | UnpckhPd128 | HaddPs128 | HsubPs128 | AddsubPs128 | HaddPd128
            | HsubPd128 | AddsubPd128 | Movddup128 | Movsldup128 | Movshdup128 | RoundPs128
            | RoundPd128 | BlendPs128 | BlendPd128 | BlendvPs128 | BlendvPd128 | DpPs128
            | DpPd128 | InsertPs128 | InsertPd128 | VpermilPs128 | Movss128 | Movsd128
            | CvtSi2Ss128 | CvtSi2Sd128 | CvtSi2Ss64_128 | CvtSi2Sd64_128 | CvtSs2Sd128
            | CvtSd2Ss128 | CvtPs2Ep32_128 | CvtEp32ToPs128 | CvttPs2Ep32_128 | CvtPs2Pd128
            | CvtPd2Ps128 | CvtPd2Ep32_128 | CvtEp32ToPd128 | CvttPd2Ep32_128 | FmaPs132
            | FmaPs213 | FmaPs231 | FmaPd132 | FmaPd213 | FmaPd231 | FmsubPs132 | FnmaddPs132
            | FnmsubPs132 | FmaddsubPs132 | FmsubaddPs132 | FmsubPd132 | FnmaddPd132
            | FnmsubPd132 | FmaddsubPd132 | FmsubaddPd132 | FmsubSs | FnmaddSs | FnmsubSs
            | FmsubSd | FnmaddSd | FnmsubSd | FmaSs | FmaSd => {
                self.emit_sse_fp_128_op(dptr, op, args);
                true
            }
            CvtPh2Ps128 | CvtPs2Ph128 => {
                self.emit_f16c_128(dptr, op, args);
                true
            }
            DivPs256 | MinPs256 | MaxPs256 | SqrtPs256 | DivPd256 | MinPd256 | MaxPd256
            | SqrtPd256 | CmpPs256 | CmpPd256 | ShufPs256 | ShufPd256 | UnpcklPs256
            | UnpckhPs256 | UnpcklPd256 | UnpckhPd256 | HaddPs256 | HsubPs256 | AddsubPs256
            | RoundPs256 | RoundPd256 | BlendPs256 | BlendPd256 | BlendvPs256 | BlendvPd256
            | VpermilPs256 | VpermilPd256 | Vperm2f128 | Vinsertf128 | Vextractf128
            | AddsubPd256 | DpPs256 | RcpPs256 | RsqrtPs256 | VpermilvarPs128 | VpermilvarPd128
            | Vbroadcastss | Vbroadcastsd | CvtPs2Ep32_256 | CvtEp32ToPs256 | CvttPs2Ep32_256
            | CvtPs2Pd256 | CvtPd2Ps256 | CvtPd2Ep32_256 | CvtEp32ToPd256 | CvttPd2Ep32_256
            | CvtPh2Ps256 | CvtPs2Ph256 | VpermilvarPs256 | VpermilvarPd256 | FmaPs132v256
            | FmaPs213v256 | FmaPs231v256 | FmaPd132v256 | FmaPd213v256 | FmaPd231v256
            | FmsubPs132v256 | FnmaddPs132v256 | FnmsubPs132v256 | FmaddsubPs132v256
            | FmsubaddPs132v256 | FmsubPd132v256 | FnmaddPd132v256 | FnmsubPd132v256
            | FmaddsubPd132v256 | FmsubaddPd132v256 => {
                self.emit_avx_fp_256_op(dptr, op, args);
                true
            }
            _ => self.emit_evex_512_dispatch(dptr, op, args).unwrap_or(false),
        }
    }
}

impl X86Codegen {
    /// EVEX-512 arm group (split out of `emit_simd_op` to keep the
    /// dispatch readable and under the audit-census size ratchet).
    fn emit_evex_512_packed(
        &mut self,
        dptr: &Value,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> Option<bool> {
        use IntrinsicOp::*;
        Some(match op {
            Paddb512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddb", true);
                true
            }
            Paddw512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddw", true);
                true
            }
            Paddd512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddd", true);
                true
            }
            Paddq512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddq", true);
                true
            }
            Psubb512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubb", false);
                true
            }
            Psubw512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubw", false);
                true
            }
            Psubd512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubd", false);
                true
            }
            Psubq512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubq", false);
                true
            }
            Paddsb512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddsb", true);
                true
            }
            Paddsw512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddsw", true);
                true
            }
            Paddusb512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddusb", true);
                true
            }
            Paddusw512 => {
                self.emit_evex_binary_512(dptr, args, "vpaddusw", true);
                true
            }
            Psubsb512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubsb", false);
                true
            }
            Psubsw512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubsw", false);
                true
            }
            Psubusb512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubusb", false);
                true
            }
            Psubusw512 => {
                self.emit_evex_binary_512(dptr, args, "vpsubusw", false);
                true
            }
            Pavgb512 => {
                self.emit_evex_binary_512(dptr, args, "vpavgb", true);
                true
            }
            Pavgw512 => {
                self.emit_evex_binary_512(dptr, args, "vpavgw", true);
                true
            }
            Pmaxub512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxub", true);
                true
            }
            Pminub512 => {
                self.emit_evex_binary_512(dptr, args, "vpminub", true);
                true
            }
            Pmaxuw512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxuw", true);
                true
            }
            Pminuw512 => {
                self.emit_evex_binary_512(dptr, args, "vpminuw", true);
                true
            }
            Pmaxsb512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxsb", true);
                true
            }
            Pminsb512 => {
                self.emit_evex_binary_512(dptr, args, "vpminsb", true);
                true
            }
            Pmaxsw512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxsw", true);
                true
            }
            Pminsw512 => {
                self.emit_evex_binary_512(dptr, args, "vpminsw", true);
                true
            }
            Pmaxsd512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxsd", true);
                true
            }
            Pminsd512 => {
                self.emit_evex_binary_512(dptr, args, "vpminsd", true);
                true
            }
            Pmaxud512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxud", true);
                true
            }
            Pminud512 => {
                self.emit_evex_binary_512(dptr, args, "vpminud", true);
                true
            }
            Pmaxsq512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxsq", true);
                true
            }
            Pminsq512 => {
                self.emit_evex_binary_512(dptr, args, "vpminsq", true);
                true
            }
            Pmaxuq512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaxuq", true);
                true
            }
            Pminuq512 => {
                self.emit_evex_binary_512(dptr, args, "vpminuq", true);
                true
            }
            Pcmpeqd512 => {
                self.emit_evex_binary_512(dptr, args, "vpcmpeqd", true);
                true
            }
            Pcmpeqq512 => {
                self.emit_evex_binary_512(dptr, args, "vpcmpeqq", true);
                true
            }
            Pcmpgtb512 => {
                self.emit_evex_binary_512(dptr, args, "vpcmpgtb", false);
                true
            }
            Pcmpgtw512 => {
                self.emit_evex_binary_512(dptr, args, "vpcmpgtw", false);
                true
            }
            Pcmpgtd512 => {
                self.emit_evex_binary_512(dptr, args, "vpcmpgtd", false);
                true
            }
            Pcmpgtq512 => {
                self.emit_evex_binary_512(dptr, args, "vpcmpgtq", false);
                true
            }
            Psadbw512 => {
                self.emit_evex_binary_512(dptr, args, "vpsadbw", true);
                true
            }
            Pmaddubsw512 => {
                // Unsigned x signed byte-pair multiply-add: NON-commutative.
                // Intel SDM VPMADDUBSW reads src1 (EVEX.vvvv) as UNSIGNED
                // bytes and src2 (r/m) as SIGNED bytes.  In AT&T order
                // `vpmaddubsw src2, src1, dst` the register slot is src1, so
                // IR args[0] (the unsigned stream) must reach the REGISTER
                // and args[1] (the signed weights) may reach r/m.
                //
                // `commutative = true` took the `(Some(m0), _)` arm whenever
                // args[0] was foldable -- the common
                // `_mm512_maddubs_epi16(_mm512_loadu_si512(p), w)` shape --
                // which put args[1] in vvvv and the UNSIGNED stream in r/m,
                // computing u(args[1]) * s(args[0]).  Every product with a
                // high bit set in either byte was wrong (SA-05).
                //
                // The 128-bit table (`sse128_mnemonic_commutative`) excludes
                // `pmaddubsw` and the 256-bit twin passes `false`
                // (`VecMaddubsU8x32`); only this arm had drifted.  Keeping
                // `false` still folds the RIGHT operand from memory through
                // the `(None, Some(m1))` arm, so this costs no instruction
                // in the safe direction.
                self.emit_evex_binary_512(dptr, args, "vpmaddubsw", false);
                true
            }
            Pmaddwd512 => {
                self.emit_evex_binary_512(dptr, args, "vpmaddwd", true);
                true
            }
            Pmullw512 => {
                self.emit_evex_binary_512(dptr, args, "vpmullw", true);
                true
            }
            Pmulhw512 => {
                self.emit_evex_binary_512(dptr, args, "vpmulhw", true);
                true
            }
            Pmulhuw512 => {
                self.emit_evex_binary_512(dptr, args, "vpmulhuw", true);
                true
            }
            Pmulld512 => {
                self.emit_evex_binary_512(dptr, args, "vpmulld", true);
                true
            }
            Pmuludq512 => {
                self.emit_evex_binary_512(dptr, args, "vpmuludq", true);
                true
            }
            Pxor512 => {
                self.emit_evex_binary_512(dptr, args, "vpxorq", true);
                true
            }
            Por512 => {
                self.emit_evex_binary_512(dptr, args, "vporq", true);
                true
            }
            Pand512 => {
                self.emit_evex_binary_512(dptr, args, "vpandq", true);
                true
            }
            Pandn512 => {
                self.emit_evex_binary_512(dptr, args, "vpandnq", false);
                true
            }
            Pshufb512 => {
                self.emit_evex_binary_512(dptr, args, "vpshufb", false);
                true
            }
            Punpcklbw512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpcklbw", false);
                true
            }
            Punpcklwd512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpcklwd", false);
                true
            }
            Punpckldq512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpckldq", false);
                true
            }
            Punpcklqdq512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpcklqdq", false);
                true
            }
            Punpckhbw512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpckhbw", false);
                true
            }
            Punpckhwd512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpckhwd", false);
                true
            }
            Punpckhdq512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpckhdq", false);
                true
            }
            Punpckhqdq512 => {
                self.emit_evex_binary_512(dptr, args, "vpunpckhqdq", false);
                true
            }
            _ => return None,
        })
    }

    /// Pack/unpack, abs/popcnt, shifts-by-imm, shuffles, align, ternary and
    /// vpclmul 512-bit ops.
    fn emit_evex_512_lane(
        &mut self,
        dptr: &Value,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> Option<bool> {
        use IntrinsicOp::*;
        Some(match op {
            Packsswb512 => {
                self.emit_evex_binary_512(dptr, args, "vpacksswb", false);
                true
            }
            Packuswb512 => {
                self.emit_evex_binary_512(dptr, args, "vpackuswb", false);
                true
            }
            Packssdw512 => {
                self.emit_evex_binary_512(dptr, args, "vpackssdw", false);
                true
            }
            Packusdw512 => {
                self.emit_evex_binary_512(dptr, args, "vpackusdw", false);
                true
            }
            // ---- unary ----
            Pabsb512 => {
                self.emit_evex_unary_512(dptr, args, "vpabsb");
                true
            }
            Pabsw512 => {
                self.emit_evex_unary_512(dptr, args, "vpabsw");
                true
            }
            Pabsd512 => {
                self.emit_evex_unary_512(dptr, args, "vpabsd");
                true
            }
            Pabsq512 => {
                self.emit_evex_unary_512(dptr, args, "vpabsq");
                true
            }
            Popcntb512 => {
                self.emit_evex_unary_512(dptr, args, "vpopcntb");
                true
            }
            Popcntw512 => {
                self.emit_evex_unary_512(dptr, args, "vpopcntw");
                true
            }
            Popcntd512 => {
                self.emit_evex_unary_512(dptr, args, "vpopcntd");
                true
            }
            Popcntq512 => {
                self.emit_evex_unary_512(dptr, args, "vpopcntq");
                true
            }
            // ---- shifts / shuffles with immediate ----
            Psllwi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsllw");
                true
            }
            Psrlwi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsrlw");
                true
            }
            Psrawi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsraw");
                true
            }
            Psllidi512 => {
                self.emit_evex_shift_512(dptr, args, "vpslld");
                true
            }
            Psrlidi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsrld");
                true
            }
            Psradi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsrad");
                true
            }
            Psllqi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsllq");
                true
            }
            Psrlqi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsrlq");
                true
            }
            Psraqi512 => {
                self.emit_evex_shift_512(dptr, args, "vpsraq");
                true
            }
            Pshufd512 => {
                self.emit_evex_imm_512(dptr, args, "vpshufd");
                true
            }
            Pshuflw512 => {
                self.emit_evex_imm_512(dptr, args, "vpshuflw");
                true
            }
            Pshufhw512 => {
                self.emit_evex_imm_512(dptr, args, "vpshufhw");
                true
            }
            Palignr512 => {
                self.emit_evex_3src_imm_512(dptr, args, "vpalignr");
                true
            }
            // AVX-512F, unlike vpalignr (BW): the qword/dword rotate behind
            // `_mm512_alignr_epi64`/`_mm512_alignr_epi32`.
            Valignq512 => {
                self.emit_evex_3src_imm_512(dptr, args, "valignq");
                true
            }
            Valignd512 => {
                self.emit_evex_3src_imm_512(dptr, args, "valignd");
                true
            }
            // ---- 3-source with immediate ----
            TernaryLogic512 => {
                self.emit_evex_ternary_512(dptr, args, "vpternlogd");
                true
            }
            Vpclmulqdq512 => {
                self.emit_evex_3src_imm_512(dptr, args, "vpclmulqdq");
                true
            }
            _ => return None,
        })
    }

    /// Dispatch for the generic-SIMD 512-bit IntrinsicOps: packed-integer
    /// ops first, then lane/ternary ops. `None` means "not a 512-bit op"
    /// and the caller falls through to the SSE/AVX emitters.
    fn emit_evex_512_dispatch(
        &mut self,
        dptr: &Value,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> Option<bool> {
        self.emit_evex_512_packed(dptr, op, args)
            .or_else(|| self.emit_evex_512_lane(dptr, op, args))
    }
}

impl X86Codegen {
    /// `inst $imm, src(zmm), dst` where dst is a 128/256-bit register
    /// (vextracti32x4 etc.). Result width = class of the op.
    fn emit_evex_extract_512(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        dst_reg: &'static str,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let imm = self.simd_imm(&args[1]);
        let src = self.zmm_source(&args[0], "zmm0");
        self.state.emit_fmt(format_args!(
            "    {} ${}, %{}, %{}",
            inst, imm, src, dst_reg
        ));
        if dst_reg == "ymm0" {
            self.avx_store_dest(dest_ptr);
        } else {
            self.state.vec_claim_live_reg(dest_ptr.0, dst_reg);
            let m = reg_width_move(dst_reg);
            if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
                self.state
                    .emit_fmt(format_args!("    {} %{}, {}", m, dst_reg, mem));
            } else {
                self.value_to_reg(dest_ptr, "rax");
                self.state
                    .emit_fmt(format_args!("    {} %{}, (%rax)", m, dst_reg));
            }
        }
    }

    /// Broadcast 128/256-bit memory into a 512-bit register.
    fn emit_evex_mem_broadcast_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        // args[0] is a pointer to 16/32 bytes.
        self.operand_to_reg(&args[0], "rax");
        let target = self.zmm_target(dest_ptr);
        self.state
            .emit_fmt(format_args!("    {} (%rax), %{}", inst, target));
        self.zmm_commit(dest_ptr, target);
    }

    /// Broadcast a GPR value into a 512-bit register (vpbroadcastb/w/d/q).
    fn emit_evex_gpr_broadcast_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.operand_to_reg(&args[0], "rax");
        let reg = if matches!(inst, "vpbroadcastq") {
            "rax"
        } else {
            "eax"
        };
        let target = self.zmm_target(dest_ptr);
        self.state
            .emit_fmt(format_args!("    {} %{}, %{}", inst, reg, target));
        self.zmm_commit(dest_ptr, target);
    }

    /// VEX.128 writes zero bits 128..MAXVL, including the upper ZMM lanes.
    /// This is both a zero-extension and a legal implementation of the cast
    /// whose upper lanes are unspecified. Never read 64 bytes from a 16-byte
    /// source merely because the destination is 512 bits wide.
    fn emit_zext128_512(&mut self, dest_ptr: &Value, args: &[Operand]) {
        self.emit_cast_to512(dest_ptr, args, "xmm0");
    }

    /// 512 -> 256 cast (keep low 256 bits).
    fn emit_cast512_256(&mut self, dest_ptr: &Value, args: &[Operand]) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if let Some(home) = self.zmm_home_of(&args[0]) {
            // Pure AVX-512F EVEX.512 extraction of low 256 bits (no AVX-512VL
            // required to name `zmm16..31`).
            self.state
                .emit_fmt(format_args!("    vextracti64x4 $0, %{}, %ymm0", home));
            self.avx_store_dest(dest_ptr);
            return;
        }
        self.evex_load_arg(&args[0]);
        self.avx_store_dest(dest_ptr);
    }

    /// Narrow -> 512 cast; zeroing the undefined upper lanes is legal.
    fn emit_cast_to512(&mut self, dest_ptr: &Value, args: &[Operand], reg: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if let Some(m) = self.evex_arg_mem(&args[0]) {
            self.state
                .emit_fmt(format_args!("    vmovdqu {}, %{}", m, reg));
        } else {
            self.operand_to_reg(&args[0], "rax");
            self.state
                .emit_fmt(format_args!("    vmovdqu (%rax), %{}", reg));
        }
        self.evex_store_dest(dest_ptr);
    }

    /// EVEX widening reads 32 bytes and writes 64; narrowing does the reverse.
    /// Fold the exact-width memory tuple, avoiding a separate source load.
    fn emit_evex_convert_512(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        src_reg: &'static str,
        dst_reg: &'static str,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if dst_reg == "ymm0" {
            // Narrowing 512 -> 256: `args[0]` may live in a ZMM home.
            if let Some(home) = self.zmm_home_of(&args[0]) {
                self.state
                    .emit_fmt(format_args!("    {} %{}, %ymm0", inst, home));
            } else if let Some(mem) = self.evex_arg_mem(&args[0]) {
                self.state
                    .emit_fmt(format_args!("    {} {}, %ymm0", inst, mem));
            } else {
                self.simd_load_arg_to(&args[0], src_reg);
                self.state
                    .emit_fmt(format_args!("    {} %{}, %ymm0", inst, src_reg));
            }
            self.avx_store_dest(dest_ptr);
        } else {
            // Widening 256 -> 512: `dest_ptr` may live in a ZMM home.
            let target = self.zmm_target(dest_ptr);
            if let Some(mem) = self.evex_arg_mem(&args[0]) {
                self.state
                    .emit_fmt(format_args!("    {} {}, %{}", inst, mem, target));
            } else {
                self.simd_load_arg_to(&args[0], src_reg);
                self.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, src_reg, target));
            }
            self.zmm_commit(dest_ptr, target);
        }
    }

    /// Unaligned 512-bit load: vmovdqu64 (ptr), %zmm0.
    fn emit_evex_load_512(&mut self, dest_ptr: &Value, args: &[Operand]) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if self.zmm_home_among(Some(dest_ptr), args, 1) {
            self.emit_evex_copy_512(dest_ptr, &args[0]);
            return;
        }
        self.operand_to_reg(&args[0], "rax");
        self.state.emit("    vmovdqu64 (%rax), %zmm0");
        self.evex_store_dest(dest_ptr);
    }

    /// Copy 64 bytes from `src` to `dest_ptr`. Each of the two is an object
    /// in a register or the address of 64 bytes; the callers come here when
    /// at least one is a register. This is what `Loadu512` and `Storeu512`
    /// both are, and a 64-byte `Memcpy` that touches a home has become a
    /// `Storeu512` (`backend::x86_zmm_homes`).
    fn emit_evex_copy_512(&mut self, dest_ptr: &Value, src: &Operand) {
        match (self.zmm_home(dest_ptr.0), self.zmm_home_of(src)) {
            (Some(to), Some(from)) => {
                if to != from {
                    self.state
                        .emit_fmt(format_args!("    vmovdqa64 %{}, %{}", from, to));
                }
            }
            // Straight from the memory into the home.
            (Some(to), None) => self.evex_load_arg_to(src, to),
            (None, Some(from)) => self.evex_write_memory_from(dest_ptr, from),
            // Memory to memory, through the scratch register.
            (None, None) => {
                self.evex_load_arg_to(src, "zmm0");
                self.evex_write_memory_from(dest_ptr, "zmm0");
            }
        }
    }

    /// Unaligned 512-bit store: vmovdqu64 %zmm0, (ptr).
    fn emit_evex_store_512(&mut self, dest_ptr: &Option<Value>, args: &[Operand]) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let Some(ptr) = dest_ptr else { return };
        if self.zmm_home_among(Some(ptr), args, 1) {
            self.emit_evex_copy_512(ptr, &args[0]);
            return;
        }
        self.evex_load_arg(&args[0]);
        self.value_to_reg(ptr, "rax");
        self.state.emit("    vmovdqu64 %zmm0, (%rax)");
    }

    /// Move a GPR mask into k1 (scratch; never survives the intrinsic).
    fn simd_gpr_to_k1(&mut self, mask_arg: &Operand) {
        self.operand_to_reg(mask_arg, "rax");
        self.state.emit("    kmovq %rax, %k1");
    }

    /// Masked zeroing load: vmovdqu8 (ptr), %zmm0{%k1}{z}.
    fn emit_maskz_load(&mut self, dest_ptr: &Value, args: &[Operand], reg: &'static str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.simd_gpr_to_k1(&args[0]);
        self.operand_to_reg(&args[1], "rax");
        if reg == "zmm0" {
            let target = self.zmm_target(dest_ptr);
            self.state
                .emit_fmt(format_args!("    vmovdqu8 (%rax), %{}{{%k1}}{{z}}", target));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        self.state
            .emit_fmt(format_args!("    vmovdqu8 (%rax), %{}{{%k1}}{{z}}", reg));
        if reg == "ymm0" {
            self.avx_store_dest(dest_ptr);
        } else {
            self.state.vec_claim_live_reg(dest_ptr.0, reg);
            if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
                self.state.emit_fmt(format_args!(
                    "    {} %{}, {}",
                    reg_width_move(reg),
                    reg,
                    mem
                ));
            } else {
                self.value_to_reg(dest_ptr, "rax");
                self.state
                    .emit_fmt(format_args!("    {} %{}, (%rax)", reg_width_move(reg), reg));
            }
        }
    }

    /// Masked merge load: vmovdqu8 (ptr), %reg{%k1}.
    fn emit_mask_load(&mut self, dest_ptr: &Value, args: &[Operand], reg: &'static str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        // args: (mask, ptr, old) — old provides the merge base.
        if reg == "zmm0" {
            let target = self.zmm_tied_target(dest_ptr, &args[2], &[]);
            self.simd_gpr_to_k1(&args[0]);
            self.operand_to_reg(&args[1], "rax");
            self.state
                .emit_fmt(format_args!("    vmovdqu8 (%rax), %{}{{%k1}}", target));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        self.simd_load_arg_to(&args[2], reg);
        self.simd_gpr_to_k1(&args[0]);
        self.operand_to_reg(&args[1], "rax");
        self.state
            .emit_fmt(format_args!("    vmovdqu8 (%rax), %{}{{%k1}}", reg));
        if reg == "ymm0" {
            self.avx_store_dest(dest_ptr);
        } else {
            self.state.vec_claim_live_reg(dest_ptr.0, reg);
            if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
                self.state.emit_fmt(format_args!(
                    "    {} %{}, {}",
                    reg_width_move(reg),
                    reg,
                    mem
                ));
            } else {
                self.value_to_reg(dest_ptr, "rax");
                self.state
                    .emit_fmt(format_args!("    {} %{}, (%rax)", reg_width_move(reg), reg));
            }
        }
    }

    /// Masked store: vmovdqu8 %reg, (ptr){%k1}.
    fn emit_mask_store(&mut self, dest_ptr: &Option<Value>, args: &[Operand], reg: &'static str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let Some(ptr) = dest_ptr else { return };
        // args: (mask, val) — the destination pointer was moved to dest_ptr.
        self.simd_gpr_to_k1(&args[0]);
        let src = if reg == "zmm0" {
            self.zmm_source(&args[1], "zmm0")
        } else {
            self.simd_load_arg_to(&args[1], reg);
            reg
        };
        self.value_to_reg(ptr, "rax");
        self.state
            .emit_fmt(format_args!("    vmovdqu8 %{}, (%rax){{%k1}}", src));
    }

    /// AVX1/AVX2 masked-memory mnemonic (`vmaskmovps`/`vmaskmovpd`, AVX1;
    /// `vpmaskmovd`/`vpmaskmovq`, AVX2).  Pinned against gcc 16.2 `-mavx2`
    /// output: the AT&T spellings are `vmaskmovps MEM, %mask, %dst` for the
    /// load form and `vmaskmovps %src, %mask, MEM` for the store form — the

    /// Masked zeroing maddubs: vpmaddubsw %zmm_b, %zmm_a, %target{%k1}{z}.
    fn emit_maskz_maddubs_512(&mut self, dest_ptr: &Value, args: &[Operand]) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.simd_gpr_to_k1(&args[0]);
        let a = self.zmm_source(&args[1], "zmm1");
        let b = self.zmm_source_rm(&args[2], "zmm2");
        let target = self.zmm_target(dest_ptr);
        self.state.emit_fmt(format_args!(
            "    vpmaddubsw {}, %{}, %{}{{%k1}}{{z}}",
            b, a, target
        ));
        self.zmm_commit(dest_ptr, target);
    }

    /// Masked zeroing broadcast: vpbroadcast* %gpr, %target{%k1}{z}.
    fn emit_maskz_set1_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        self.simd_gpr_to_k1(&args[0]);
        self.operand_to_reg(&args[1], "rax");
        let reg = if matches!(inst, "vpbroadcastq") {
            "rax"
        } else {
            "eax"
        };
        let target = self.zmm_target(dest_ptr);
        self.state.emit_fmt(format_args!(
            "    {} %{}, %{}{{%k1}}{{z}}",
            inst, reg, target
        ));
        self.zmm_commit(dest_ptr, target);
    }

    /// Masked zeroing insert: vinserti* $imm, %xmm_src, %zmm_base, %target{%k1}{z}.
    fn emit_maskz_insert_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let imm = self.simd_imm(&args[3]);
        self.simd_gpr_to_k1(&args[0]);
        let src_reg = if matches!(inst, "vinserti32x8" | "vinserti64x4") {
            "ymm2"
        } else {
            "xmm2"
        };
        self.simd_load_arg_to(&args[2], src_reg); // inserted src (b)
        let base = self.zmm_source(&args[1], "zmm1"); // dst base (a)
        let target = self.zmm_target(dest_ptr);
        self.state.emit_fmt(format_args!(
            "    {} ${}, %{}, %{}, %{}{{%k1}}{{z}}",
            inst, imm, src_reg, base, target
        ));
        self.zmm_commit(dest_ptr, target);
    }

    /// Masked zeroing extract: vextracti* $imm, %zmm_src, %dst_reg{%k1}{z}.
    fn emit_maskz_extract(
        &mut self,
        dest_ptr: &Value,
        args: &[Operand],
        inst: &str,
        dst_reg: &'static str,
    ) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let imm = self.simd_imm(&args[2]);
        self.simd_gpr_to_k1(&args[0]);
        let src = self.zmm_source(&args[1], "zmm0");
        self.state.emit_fmt(format_args!(
            "    {} ${}, %{}, %{}{{%k1}}{{z}}",
            inst, imm, src, dst_reg
        ));
        if dst_reg == "ymm0" {
            self.avx_store_dest(dest_ptr);
        } else {
            self.state.vec_claim_live_reg(dest_ptr.0, dst_reg);
            if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
                self.state.emit_fmt(format_args!(
                    "    {} %{}, {}",
                    reg_width_move(dst_reg),
                    dst_reg,
                    mem
                ));
            } else {
                self.value_to_reg(dest_ptr, "rax");
                self.state.emit_fmt(format_args!(
                    "    {} %{}, (%rax)",
                    reg_width_move(dst_reg),
                    dst_reg
                ));
            }
        }
    }

    /// Masked (zeroing or merging) 128-bit pshufb: vpshufb %xmm_c, %xmm_b, %xmm_a{%k1}[{z}].
    /// _mm_mask_shuffle_epi8(src, k, a, b) / _mm_maskz_shuffle_epi8(k, a, b).
    fn emit_maskz_shuffle_epi8_128(&mut self, dest_ptr: &Value, args: &[Operand], zeroing: bool) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let mask = &args[0];
        let zsuf = if zeroing { "{z}" } else { "" };
        if zeroing {
            self.simd_gpr_to_k1(mask);
            self.evex_load_arg_to(&args[1], "xmm1");
            self.evex_load_arg_to(&args[2], "xmm2");
            self.state.emit_fmt(format_args!(
                "    vpshufb %xmm2, %xmm1, %xmm0{{%k1}}{}",
                zsuf
            ));
        } else {
            // merge: dest = src (first arg) merged with shuffle result
            self.evex_load_arg_to(&args[1], "xmm0"); // src (dest)
            self.simd_gpr_to_k1(mask);
            self.evex_load_arg_to(&args[2], "xmm1"); // a
            self.evex_load_arg_to(&args[3], "xmm2"); // b
            self.state
                .emit_fmt(format_args!("    vpshufb %xmm2, %xmm1, %xmm0{{%k1}}"));
        }
        self.state.vec_claim_live_reg(dest_ptr.0, "xmm0");
        if let Some(mem) = self.value_ptr_mem_operand(dest_ptr.0) {
            self.state
                .emit_fmt(format_args!("    vmovdqu %xmm0, {}", mem));
        } else {
            self.value_to_reg(dest_ptr, "rax");
            self.state.emit("    vmovdqu %xmm0, (%rax)");
        }
    }

    /// 512-bit VNNI dot-product: args (a, b, c) -> `vpdpbusd %C, %B, %A`
    /// (dst = a + b*c; AT&T: r/m = c, vvvv = b, dest = a — verified against
    /// GCC's _mm512_dpbusd_epi32(a, b, c) codegen).
    fn emit_evex_vpdpbusd_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if self.zmm_home_among(Some(dest_ptr), args, 3) {
            // The accumulator is source and destination; see the ternary.
            let b = self.zmm_source(&args[1], "zmm2");
            let c = self.zmm_source_rm(&args[2], "zmm1");
            let target = self.zmm_tied_target(dest_ptr, &args[0], &[&args[1], &args[2]]);
            self.state
                .emit_fmt(format_args!("    {} {}, %{}, %{}", inst, c, b, target));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        self.evex_load_arg_to(&args[2], "zmm1"); // c (r/m)
        self.evex_load_arg_to(&args[1], "zmm2"); // b (vvvv)
        self.evex_load_arg_to(&args[0], "zmm0"); // a (dest)
        self.state
            .emit_fmt(format_args!("    {} %zmm1, %zmm2, %zmm0", inst));
        self.evex_store_dest(dest_ptr);
    }

    /// 512-bit FMA: args (a, b, c) -> vfmadd132ps %zmm_c, %zmm_b, %zmm_a.
    /// Emit an EVEX FMA3 (`vfmadd{132,213,231}{ps,pd}`) for `args = [a, b, c]`.
    ///
    /// SA-11: the 213 and 231 spellings don't share the 132 operand placement.
    /// Intel SDM maps the three digit permutations onto the three operand
    /// roles as
    ///
    /// ```text
    /// 132:  dst = dst   * src3 + src2     (destination is multiplicand 1)
    /// 213:  dst = src2  * dst  + src3     (destination is multiplicand 2)
    /// 231:  dst = src2  * src3 + dst      (destination is the ADDEND)
    /// ```
    ///
    /// so with a fixed reading of `args` as `[a, b, c]` the three mnemonic
    /// suffixes call for three *different* implicit roles for the destination
    /// register.  The old code loaded `%zmm0 = a`, `%zmm1 = b` (r/m),
    /// `%zmm2 = c` (vvvv) and emitted `%zmm1, %zmm2, %zmm0` for all six, which
    /// is right for 132, right for 213 only because the two multiplicands
    /// commute (`b·a = a·b` bit-for-bit, including signed zeros and NaN
    /// payload propagation — multiplication is commutative in IEEE 754), and
    /// WRONG for 231, which computed `b·c + a` instead of `a·b + c`.
    ///
    /// The fix keeps the mnemonic verbatim — byte-identical for the 132/213
    /// spellings a raw-builtin user already relied on — and re-assigns the
    /// register roles for 231 so the arithmetic matches the spelling:
    /// `%zmm0 = a` takes the vvvv (src2) slot, `%zmm1 = b` the r/m slot and
    /// `%zmm2 = c` the destination (addend) slot, i.e. `%zmm1, %zmm0, %zmm2`.
    /// Cost: zero instructions, one different register name.
    fn emit_evex_fma_512(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str) {
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        if self.zmm_home_among(Some(dest_ptr), args, 3) {
            // The same three roles, each operand read where it lives. The
            // operand in the destination role is the one the result
            // replaces, so it is the one that moves when something must.
            let (rm, vvvv, dst) = match fma_role_order(inst) {
                FmaRoleOrder::RmBVvvvCDstA => (1, 2, 0),
                FmaRoleOrder::RmCVvvvADstB => (2, 0, 1),
                FmaRoleOrder::RmBVvvvADstC => (1, 0, 2),
            };
            let second = self.zmm_source(&args[vvvv], "zmm2");
            let third = self.zmm_source_rm(&args[rm], "zmm1");
            let target = self.zmm_tied_target(dest_ptr, &args[dst], &[&args[vvvv], &args[rm]]);
            self.state.emit_fmt(format_args!(
                "    {} {}, %{}, %{}",
                inst, third, second, target
            ));
            self.zmm_commit(dest_ptr, target);
            return;
        }
        // Place the three operands in the roles THIS spelling's digit order
        // requires, then emit one instruction.  See `FmaRoleOrder` for the
        // measured table: 213 and 231 were both wrong before SA-11 (26.0 and
        // 38.0 instead of 22.0 with a=3, b=5, c=7).
        let (rm, vvvv, dst): (&'static str, &'static str, &'static str) = match fma_role_order(inst)
        {
            FmaRoleOrder::RmBVvvvCDstA => ("zmm1", "zmm2", "zmm0"),
            FmaRoleOrder::RmCVvvvADstB => ("zmm2", "zmm0", "zmm1"),
            FmaRoleOrder::RmBVvvvADstC => ("zmm1", "zmm0", "zmm2"),
        };
        // Load in an order that cannot clobber an already-loaded operand: the
        // three destinations are distinct, and each `evex_load_arg_to` writes
        // only its own register, so any order works -- but reading `a` first
        // keeps the instruction stream identical to the 132 case.
        self.evex_load_arg_to(&args[0], "zmm0"); // a
        self.evex_load_arg_to(&args[1], "zmm1"); // b
        self.evex_load_arg_to(&args[2], "zmm2"); // c
        self.state
            .emit_fmt(format_args!("    {} %{rm}, %{vvvv}, %{dst}", inst));
        // Store the permutation's own destination, never a fixed `%zmm0`:
        // only the 132 placement leaves its result there.
        self.evex_store_dest_from(dest_ptr, dst);
    }

    /// Scalar-result SIMD ops (mask compares, movemask, extracts to GPR,
    /// horizontal reduce). Result lands in rax and is stored to `dest`.
    fn emit_simd_scalar(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        args: &[Operand],
    ) -> bool {
        use IntrinsicOp::*;
        // RED-TEAM, two measured rounds (pinned so neither is retried blindly):
        // 1. Skipping `invalidate_vec_peephole()` for `vpcmp*` alone was a
        //    MISCOMPILE (`rt_eq_w512_epi8` returned all-ones): `evex_load_arg_to`
        //    did not evict a stale `vec_live_regs` claim when it clobbered
        //    `%zmm0`, so operand B was copied from the clobbered register.
        // 2. After fixing that eviction (below), skipping the invalidation is
        //    CORRECT (485-case three-way oracle green) but yields NO win:
        //    7579 -> 7579 instructions. The roundtrip is a property of the
        //    vector write-through HOME representation, not of this peephole.
        // A risk with zero measured benefit is not worth taking: keep the
        // unconditional invalidation, keep the eviction fix.
        self.flush_pending_vec_store_impl();
        self.state.invalidate_vec_peephole();
        let (inst, w, opcode_ok) = match op {
            CmpeqEpu8Mask128 | CmpeqEpu8Mask256 | CmpeqEpu8Mask512 => ("vpcmpub", 0, true),
            CmpEpi8Mask128 | CmpEpi8Mask256 | CmpEpi8Mask512 => ("vpcmpb", 0, true),
            CmpeqEpu16Mask512 | CmpEpu16Mask128 | CmpEpu16Mask256 => ("vpcmpuw", 1, true),
            CmpEpi16Mask512 | CmpEpi16Mask128 | CmpEpi16Mask256 => ("vpcmpw", 1, true),
            CmpeqEpu32Mask512 | CmpEpu32Mask128 | CmpEpu32Mask256 => ("vpcmpud", 0, true),
            CmpEpi32Mask512 | CmpEpi32Mask128 | CmpEpi32Mask256 => ("vpcmpd", 0, true),
            CmpeqEpu64Mask512 | CmpEpu64Mask128 | CmpEpu64Mask256 => ("vpcmpuq", 1, true),
            CmpEpi64Mask512 | CmpEpi64Mask128 | CmpEpi64Mask256 => ("vpcmpq", 1, true),
            MovemaskPs128 => ("movmskps", 0, true),
            MovemaskPd128 => ("movmskpd", 0, true),
            MovemaskPs256 => ("vmovmskps", 0, true),
            MovemaskPd256 => ("vmovmskpd", 0, true),
            ExtractPs128 => ("extractps", 0, true),
            CvtSs2Si128 => ("cvtss2si", 0, true),
            CvtSd2Si128 => ("cvtsd2si", 0, true),
            CvttSs2Si128 => ("cvttss2si", 0, true),
            CvttSd2Si128 => ("cvttsd2si", 0, true),
            TestzPs128 => ("vtestps", 0, true),
            TestzPs256 => ("vtestps", 0, true),
            CmpPs512 => ("vcmpps", 0, true),
            CmpPd512 => ("vcmppd", 0, true),
            ReduceAddEpu32_512 => ("__reduce_add_epu32", 0, false),
            ReduceAddEpu64_512 => ("__reduce_add_epu64", 0, false),
            _ => return false,
        };
        let _ = (w, opcode_ok);
        match op {
            CmpPs512 | CmpPd512 => {
                // args: (a, b, imm). `vcmp{ps,pd}` writes one k-bit per lane
                // into %k1 (EVEX zeroes the bits above the lane count), so the
                // 16-bit `kmovw` yields the exact __mmask8 (pd) / __mmask16 (ps).
                let imm = self.simd_imm(&args[2]);
                self.flush_pending_vec_store_impl();
                self.state.invalidate_vec_peephole();
                self.evex_load_arg(&args[0]);
                self.evex_load_arg_to(&args[1], "zmm1");
                self.state
                    .emit_fmt(format_args!("    {} ${}, %zmm1, %zmm0, %k1", inst, imm));
                self.state.emit("    kmovw %k1, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            CmpeqEpu8Mask128 | CmpeqEpu8Mask256 | CmpeqEpu8Mask512 | CmpEpi8Mask128
            | CmpEpi8Mask256 | CmpEpi8Mask512 | CmpeqEpu16Mask512 | CmpEpu16Mask128
            | CmpEpu16Mask256 | CmpEpi16Mask512 | CmpEpi16Mask128 | CmpEpi16Mask256
            | CmpeqEpu32Mask512 | CmpEpu32Mask128 | CmpEpu32Mask256 | CmpEpi32Mask512
            | CmpEpi32Mask128 | CmpEpi32Mask256 | CmpeqEpu64Mask512 | CmpEpu64Mask128
            | CmpEpu64Mask256 | CmpEpi64Mask512 | CmpEpi64Mask128 | CmpEpi64Mask256 => {
                // args: (a, b, imm) — vpcmp* $imm, src2, src1, %k1; narrowest kmov*
                //
                // RED-TEAM, two rounds with OPPOSITE measured verdicts:
                // * Round 10 folded B via the STACK-SLOT `evex_arg_mem` gate.
                //   Correct but NET-NEGATIVE (7579 -> 7963): that gate flushes
                //   deferred stores the register path elides, and over-aligned
                //   512-bit homes did not resolve at all.  REJECTED.
                // * Round 11 removed the HOME from the IR instead (copy-chain
                //   collapse + the audited `fuse_vector_loads` alias proof
                //   forward the load's original `GlobalAddr` into B).  There
                //   is now no home and no deferred store to flush, so the
                //   dedicated `mask_cmp_global_mem` gate below IS profitable:
                //   it deletes `leaq B(%rip),%rax` + `vmovdqu (%rax),%reg_b`
                //   from EVERY runtime mask compare.  The rejected slot gate
                //   stays untouched for all other intrinsic families.
                let (reg_a, reg_b) = match op {
                    CmpeqEpu8Mask512 | CmpEpi8Mask512 | CmpeqEpu16Mask512 | CmpEpi16Mask512
                    | CmpeqEpu32Mask512 | CmpEpi32Mask512 | CmpeqEpu64Mask512 | CmpEpi64Mask512 => {
                        ("zmm0", "zmm1")
                    }
                    CmpeqEpu8Mask256 | CmpEpi8Mask256 | CmpEpu16Mask256 | CmpEpi16Mask256
                    | CmpEpu32Mask256 | CmpEpi32Mask256 | CmpEpu64Mask256 | CmpEpi64Mask256 => {
                        ("ymm0", "ymm1")
                    }
                    _ => ("xmm0", "xmm1"),
                };
                let reg_a = if reg_a == "zmm0" {
                    match self.zmm_home_of(&args[0]) {
                        Some(home) => home,
                        None => {
                            if !self.emit_mask_cmp_global_load(&args[0], reg_a) {
                                self.simd_load_arg_to(&args[0], reg_a);
                            }
                            reg_a
                        }
                    }
                } else if reg_a == "ymm0" {
                    match &args[0] {
                        Operand::Value(v) => self.ymm_assigned(v.0).unwrap_or_else(|| {
                            if !self.emit_mask_cmp_global_load(&args[0], reg_a) {
                                self.simd_load_arg_to(&args[0], reg_a);
                            }
                            reg_a
                        }),
                        _ => {
                            if !self.emit_mask_cmp_global_load(&args[0], reg_a) {
                                self.simd_load_arg_to(&args[0], reg_a);
                            }
                            reg_a
                        }
                    }
                } else {
                    if !self.emit_mask_cmp_global_load(&args[0], reg_a) {
                        self.simd_load_arg_to(&args[0], reg_a);
                    }
                    reg_a
                };
                let imm = if args.len() > 2 {
                    self.simd_imm(&args[2])
                } else {
                    0
                };
                // The second source is the register-or-memory operand.
                let b = if reg_b == "zmm1" {
                    self.mask_cmp_source_512(&args[1])
                } else if let Some(mem) = self.mask_cmp_global_mem(&args[1]) {
                    mem
                } else if reg_b == "ymm1" {
                    let src = self.ymm_source(&args[1], reg_b);
                    format!("%{src}")
                } else {
                    self.simd_load_arg_to(&args[1], reg_b);
                    format!("%{reg_b}")
                };
                self.state.emit_fmt(format_args!(
                    "    {} ${}, {}, %{}, %k1",
                    inst, imm, b, reg_a
                ));
                let (kmov, kmov_dst) =
                    Self::mask_compare_kmov(inst, op.mask_compare_vector_width().unwrap_or(64));
                self.state
                    .emit_fmt(format_args!("    {} %k1, %{}", kmov, kmov_dst));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            MovemaskPs128 | MovemaskPd128 | MovemaskPs256 | MovemaskPd256 => {
                let reg = if matches!(op, MovemaskPs256 | MovemaskPd256) {
                    self.ymm_source(&args[0], "ymm0")
                } else {
                    self.simd_load_arg_to(&args[0], "xmm0");
                    "xmm0"
                };
                self.state
                    .emit_fmt(format_args!("    {} %{}, %eax", inst, reg));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            ExtractPs128 => {
                // args: (a, imm) — extractps $imm, %xmm_a, %eax
                let imm = self.simd_imm(&args[1]);
                self.sse_load_arg(&args[0], "xmm0");
                self.state
                    .emit_fmt(format_args!("    extractps ${}, %xmm0, %eax", imm));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            CvtSs2Si128 | CvtSd2Si128 | CvttSs2Si128 | CvttSd2Si128 => {
                self.sse_load_arg(&args[0], "xmm0");
                self.state
                    .emit_fmt(format_args!("    {} %xmm0, %eax", inst));
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            TestzPs128 | TestzPs256 => {
                let (reg0, reg1) = if matches!(op, TestzPs256) {
                    (
                        self.ymm_source(&args[0], "ymm0"),
                        self.ymm_source(&args[1], "ymm1"),
                    )
                } else {
                    self.simd_load_arg_to(&args[0], "xmm0");
                    self.simd_load_arg_to(&args[1], "xmm1");
                    ("xmm0", "xmm1")
                };
                self.state
                    .emit_fmt(format_args!("    vtestps %{}, %{}", reg1, reg0));
                self.state.emit("    sete %al");
                self.state.emit("    movzbl %al, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            ReduceAddEpu32_512 => {
                // args: (a) — horizontal sum of 16x u32 (adler32 hot path).
                // 512 -> 256 -> 128 -> 64 -> 32 reduction; every step is
                // cross-lane-safe (vextract before the narrow adds, since
                // EVEX xmm/ymm destinations zero the upper bits).
                self.evex_load_arg(&args[0]);
                self.state.emit("    vextracti64x4 $1, %zmm0, %ymm1");
                self.state.emit("    vpaddd %ymm1, %ymm0, %ymm0");
                self.state.emit("    vextracti128 $1, %ymm0, %xmm1");
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpshufd $0xEE, %xmm0, %xmm1");
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpshufd $0x55, %xmm0, %xmm1");
                self.state.emit("    vpaddd %xmm1, %xmm0, %xmm0");
                self.state.emit("    vmovd %xmm0, %eax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            ReduceAddEpu64_512 => {
                // args: (a) -- the sum of the eight 64-bit lanes, halved as
                // GCC 16.2 halves it: 512 -> 256 -> 128 -> 64. (The wrapper
                // used the 32-bit reduction above and returned the sum of
                // the sixteen halves.)
                self.evex_load_arg(&args[0]);
                self.state.emit("    vextracti64x4 $1, %zmm0, %ymm1");
                self.state.emit("    vpaddq %ymm1, %ymm0, %ymm0");
                self.state.emit("    vextracti128 $1, %ymm0, %xmm1");
                self.state.emit("    vpaddq %xmm1, %xmm0, %xmm0");
                self.state.emit("    vpsrldq $8, %xmm0, %xmm1");
                self.state.emit("    vpaddq %xmm1, %xmm0, %xmm0");
                self.state.emit("    vmovq %xmm0, %rax");
                if let Some(d) = dest {
                    self.store_rax_to(d);
                }
                true
            }
            _ => false,
        }
    }
}

/// Move mnemonic for a register name: xmm/ymm -> "vmovdqu", zmm -> "vmovdqu64".
fn reg_width_move(reg: &str) -> &'static str {
    if reg.starts_with("zmm") {
        "vmovdqu64"
    } else {
        "vmovdqu"
    }
}

/// Value id of an operand, if it is a Value.
fn simd_value_id(op: &Operand) -> u32 {
    match op {
        Operand::Value(v) => v.0,
        _ => u32::MAX,
    }
}

impl X86Codegen {
    /// 128-bit SSE FP binary (2-op AT&T): `inst %xmm1, %xmm0`.
    fn emit_sse_fp_128(&mut self, dest_ptr: &Value, args: &[Operand], inst: &str, _is_ps: bool) {
        self.emit_sse_binary_128(dest_ptr, args, inst);
    }

    /// 128-bit SSE FP op dispatch (all shapes).
    fn emit_sse_fp_128_op(&mut self, dest_ptr: &Value, op: &IntrinsicOp, args: &[Operand]) {
        use IntrinsicOp::*;
        // unary 2-op (legacy SSE: no memory operand — alignment)
        let unary = |this: &mut Self, inst: &str| {
            this.sse_load_arg(&args[0], "xmm0");
            this.state
                .emit_fmt(format_args!("    {} %xmm0, %xmm0", inst));
            this.sse_store_dest(dest_ptr, "xmm0");
        };
        match op {
            SqrtPs128 => unary(self, "sqrtps"),
            RcpPs128 => unary(self, "rcpps"),
            RsqrtPs128 => unary(self, "rsqrtps"),
            SqrtSs128 => unary(self, "sqrtss"),
            RcpSs128 => unary(self, "rcpss"),
            RsqrtSs128 => unary(self, "rsqrtss"),
            SqrtPd128 => unary(self, "sqrtpd"),
            Movddup128 => unary(self, "movddup"),
            Movsldup128 => unary(self, "movsldup"),
            Movshdup128 => unary(self, "movshdup"),
            CvtPs2Ep32_128 => unary(self, "cvtps2dq"),
            CvtEp32ToPs128 => unary(self, "cvtdq2ps"),
            CvttPs2Ep32_128 => unary(self, "cvttps2dq"),
            CvtPs2Pd128 => unary(self, "cvtps2pd"),
            CvtPd2Ps128 => unary(self, "cvtpd2ps"),
            CvtPd2Ep32_128 => unary(self, "cvtpd2dq"),
            CvtEp32ToPd128 => unary(self, "cvtdq2pd"),
            CvttPd2Ep32_128 => unary(self, "cvttpd2dq"),
            HaddPs128 | HsubPs128 | AddsubPs128 | HaddPd128 | HsubPd128 | AddsubPd128
            | UnpcklPs128 | UnpckhPs128 | UnpcklPd128 | UnpckhPd128 => {
                let inst = match op {
                    HaddPs128 => "haddps",
                    HsubPs128 => "hsubps",
                    AddsubPs128 => "addsubps",
                    HaddPd128 => "haddpd",
                    HsubPd128 => "hsubpd",
                    AddsubPd128 => "addsubpd",
                    UnpcklPs128 => "unpcklps",
                    UnpckhPs128 => "unpckhps",
                    UnpcklPd128 => "unpcklpd",
                    UnpckhPd128 => "unpckhpd",
                    _ => unreachable!(),
                };
                self.emit_sse_binary_128(dest_ptr, args, inst);
            }
            // 2-op with imm: cmpps/cmppd/shufps/shufpd (a, b, imm)
            CmpPs128 | CmpPd128 | ShufPs128 | ShufPd128 => {
                let inst = match op {
                    CmpPs128 => "cmpps",
                    CmpPd128 => "cmppd",
                    ShufPs128 => "shufps",
                    ShufPd128 => "shufpd",
                    _ => unreachable!(),
                };
                // Compute in %xmm2, not %xmm0. %xmm0 can hold a live operand
                // (an argument still in its ABI register, or a deferred value);
                // a destructive op on it clobbers that operand before a later
                // use reads it. The pool never allocates %xmm0..%xmm2, so
                // %xmm2 is a safe scratch. Both sources are read before any
                // write, so args[1] or args[0] in %xmm0 is copied out first.
                let imm = self.simd_imm(&args[2]);
                self.sse_load_arg(&args[1], "xmm1");
                self.sse_load_arg(&args[0], "xmm2");
                if crate::backend::x86_common::compare_predicate_is_vex_only(op, imm) {
                    // No legacy spelling for the late VEX promotion to
                    // rewrite, or to leave: `cmppd $13` is `cmppd $5`.
                    self.state
                        .emit_fmt(format_args!("    v{} ${}, %xmm1, %xmm2, %xmm2", inst, imm));
                } else {
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %xmm1, %xmm2", inst, imm));
                }
                self.sse_store_dest(dest_ptr, "xmm2");
            }
            // 1-op with imm: roundps/roundpd/vpermilps (a, imm)
            RoundPs128 | RoundPd128 | VpermilPs128 => {
                let inst = match op {
                    RoundPs128 => "roundps",
                    RoundPd128 => "roundpd",
                    VpermilPs128 => "vpermilps",
                    _ => unreachable!(),
                };
                // Computed in %xmm2 for the same reason as the compare above.
                let imm = self.simd_imm(&args[1]);
                self.sse_load_arg(&args[0], "xmm2");
                self.state
                    .emit_fmt(format_args!("    {} ${}, %xmm2, %xmm2", inst, imm));
                self.sse_store_dest(dest_ptr, "xmm2");
            }
            // blend with imm: blendps/blendpd/dpps/dppd (a, b, imm)
            BlendPs128 | BlendPd128 | DpPs128 | DpPd128 => {
                let inst = match op {
                    BlendPs128 => "blendps",
                    BlendPd128 => "blendpd",
                    DpPs128 => "dpps",
                    DpPd128 => "dppd",
                    _ => unreachable!(),
                };
                let imm = self.simd_imm(&args[2]);
                self.sse_load_arg(&args[1], "xmm1");
                self.sse_load_arg(&args[0], "xmm0");
                self.state
                    .emit_fmt(format_args!("    {} ${}, %xmm1, %xmm0", inst, imm));
                self.sse_store_dest(dest_ptr, "xmm0");
            }
            // blendv: operands (mask, a, b); mask implicit in xmm0 (legacy).
            BlendvPs128 | BlendvPd128 => {
                let inst = if matches!(op, BlendvPs128) {
                    "blendvps"
                } else {
                    "blendvpd"
                };
                self.sse_load_arg(&args[0], "xmm0"); // mask
                self.sse_load_arg(&args[1], "xmm1"); // a (dst)
                self.sse_load_arg(&args[2], "xmm2"); // b (src)
                self.state
                    .emit_fmt(format_args!("    {} %xmm2, %xmm1", inst));
                self.sse_store_dest(dest_ptr, "xmm1");
            }
            // insertps (a, b, imm): insertps $imm, %xmm_b, %xmm_a
            InsertPs128 => {
                let imm = self.simd_imm(&args[2]);
                self.sse_load_arg(&args[0], "xmm0");
                self.sse_load_arg(&args[1], "xmm1");
                self.state
                    .emit_fmt(format_args!("    insertps ${}, %xmm1, %xmm0", imm));
                self.sse_store_dest(dest_ptr, "xmm0");
            }
            // movss/movsd (a, b): movss %xmm_b, %xmm_a
            Movss128 | Movsd128 => self.emit_movs_merge_128(dest_ptr, args, op),
            // cvtsi2ss/cvtsi2sd (a, i): convert i into xmm0 holding a
            CvtSi2Ss128 | CvtSi2Sd128 => {
                let is_ss = matches!(op, CvtSi2Ss128);
                let inst = if is_ss { "cvtsi2ss" } else { "cvtsi2sd" };
                if matches!(&args[0], Operand::Value(v) if self.remat_zero_allocas.contains(&v.0)) {
                    self.flush_pending_vec_store_impl();
                    self.state.emit(if self.vex128() {
                        "    vxorps %xmm0, %xmm0, %xmm0"
                    } else if is_ss {
                        "    xorps %xmm0, %xmm0"
                    } else {
                        "    pxor %xmm0, %xmm0"
                    });
                    self.state.vec_evict_bank("xmm0");
                    self.state.sse_last_store_reg = false;
                } else {
                    self.sse_load_arg(&args[0], "xmm0");
                }
                self.operand_to_reg(&args[1], "rax");
                self.state
                    .emit_fmt(format_args!("    {} %eax, %xmm0", inst));
                self.sse_store_dest(dest_ptr, "xmm0");
            }
            CvtSi2Ss64_128 | CvtSi2Sd64_128 => {
                let is_ss = matches!(op, CvtSi2Ss64_128);
                let inst = if is_ss { "cvtsi2ss" } else { "cvtsi2sd" };
                if matches!(&args[0], Operand::Value(v) if self.remat_zero_allocas.contains(&v.0)) {
                    self.flush_pending_vec_store_impl();
                    self.state.emit(if self.vex128() {
                        "    vxorps %xmm0, %xmm0, %xmm0"
                    } else if is_ss {
                        "    xorps %xmm0, %xmm0"
                    } else {
                        "    pxor %xmm0, %xmm0"
                    });
                    self.state.vec_evict_bank("xmm0");
                    self.state.sse_last_store_reg = false;
                } else {
                    self.sse_load_arg(&args[0], "xmm0");
                }
                self.operand_to_reg(&args[1], "rax");
                self.state
                    .emit_fmt(format_args!("    {} %rax, %xmm0", inst));
                self.sse_store_dest(dest_ptr, "xmm0");
            }
            // cvtss2sd/cvtsd2ss (a, b)
            CvtSs2Sd128 | CvtSd2Ss128 => {
                let inst = if matches!(op, CvtSs2Sd128) {
                    "cvtss2sd"
                } else {
                    "cvtsd2ss"
                };
                self.emit_sse_binary_128(dest_ptr, args, inst);
            }
            // FMA 128 (a, b, c): vfmadd132ps %xmm_c, %xmm_b, %xmm_a
            // FMA 128 (packed and scalar).  Every spelling here is the 132
            // placement -- the public headers never emit 213/231 for the
            // operations added below, and `fma_role_order` decodes the digits
            // from the mnemonic rather than assuming them.
            FmaPs132 | FmaPs213 | FmaPs231 | FmaPd132 | FmaPd213 | FmaPd231 | FmsubPs132
            | FnmaddPs132 | FnmsubPs132 | FmaddsubPs132 | FmsubaddPs132 | FmsubPd132
            | FnmaddPd132 | FnmsubPd132 | FmaddsubPd132 | FmsubaddPd132 | FmsubSs | FnmaddSs
            | FnmsubSs | FmsubSd | FnmaddSd | FnmsubSd | FmaSs | FmaSd => {
                let inst = match op {
                    FmaPs132 => "vfmadd132ps",
                    FmaPs213 => "vfmadd213ps",
                    FmaPs231 => "vfmadd231ps",
                    FmaPd132 => "vfmadd132pd",
                    FmaPd213 => "vfmadd213pd",
                    FmaPd231 => "vfmadd231pd",
                    FmsubPs132 => "vfmsub132ps",
                    FnmaddPs132 => "vfnmadd132ps",
                    FnmsubPs132 => "vfnmsub132ps",
                    FmaddsubPs132 => "vfmaddsub132ps",
                    FmsubaddPs132 => "vfmsubadd132ps",
                    FmsubPd132 => "vfmsub132pd",
                    FnmaddPd132 => "vfnmadd132pd",
                    FnmsubPd132 => "vfnmsub132pd",
                    FmaddsubPd132 => "vfmaddsub132pd",
                    FmsubaddPd132 => "vfmsubadd132pd",
                    FmaSs => "vfmadd132ss",
                    FmaSd => "vfmadd132sd",
                    FmsubSs => "vfmsub132ss",
                    FnmaddSs => "vfnmadd132ss",
                    FnmsubSs => "vfnmsub132ss",
                    FmsubSd => "vfmsub132sd",
                    FnmaddSd => "vfnmadd132sd",
                    FnmsubSd => "vfnmsub132sd",
                    _ => unreachable!(),
                };
                // SA-11: place the operands in the roles this spelling's
                // digit order requires.  See `FmaRoleOrder` for the measured
                // table -- 213 and 231 both computed a different expression
                // than 132 before this fix.
                let (rm, vvvv, dst): (&'static str, &'static str, &'static str) =
                    match fma_role_order(inst) {
                        FmaRoleOrder::RmBVvvvCDstA => ("xmm1", "xmm2", "xmm0"),
                        FmaRoleOrder::RmCVvvvADstB => ("xmm2", "xmm0", "xmm1"),
                        FmaRoleOrder::RmBVvvvADstC => ("xmm1", "xmm0", "xmm2"),
                    };
                self.sse_load_arg(&args[0], "xmm0"); // a
                self.sse_load_arg(&args[1], "xmm1"); // b
                self.sse_load_arg(&args[2], "xmm2"); // c
                self.state
                    .emit_fmt(format_args!("    {} %{rm}, %{vvvv}, %{dst}", inst));
                self.sse_store_dest(dest_ptr, dst);
            }
            _ => {}
        }
    }

    /// `vdpps $imm, %ymm1, %ymm0, %ymm0`: two independent 128-bit dot products.
    fn emit_avx_dpps_256(&mut self, dest_ptr: &Value, args: &[Operand]) {
        let imm = self.simd_imm(&args[2]);
        let (a, b) = self.ymm_sources_2(&args[0], &args[1]);
        let dst = self.ymm_target(dest_ptr, "ymm0");
        self.state
            .emit_fmt(format_args!("    vdpps ${}, %{}, %{}, %{}", imm, b, a, dst));
        self.avx_store_dest_from(dest_ptr, dst);
    }

    /// `vpermilps`/`vpermilpd` (xmm, variable index): `mnemonic %xmm1, %xmm0, %xmm0`.
    fn emit_avx_vpermilvar_128(&mut self, dest_ptr: &Value, args: &[Operand], mnemonic: &str) {
        self.sse_load_arg(&args[0], "xmm0");
        self.sse_load_arg(&args[1], "xmm1");
        self.state
            .emit_fmt(format_args!("    {} %xmm1, %xmm0, %xmm0", mnemonic));
        self.sse_store_dest(dest_ptr, "xmm0");
    }

    /// 128-bit F16C half-float converts: `vcvtph2ps` and `vcvtps2ph`.
    ///
    /// Both are VEX-only, so they cannot use the legacy-SSE `unary` closure of
    /// `emit_sse_fp_128_op`, which would emit a non-VEX encoding. `vcvtph2ps`
    /// reads only the low 64 bits of its source and may fold a memory source;
    /// the 16-byte source home covers that read. `vcvtps2ph` takes its rounding
    /// control as an imm8 that the lowering has already range-checked.
    fn emit_f16c_128(&mut self, dest_ptr: &Value, op: &IntrinsicOp, args: &[Operand]) {
        match op {
            IntrinsicOp::CvtPh2Ps128 => {
                let dst = self.xmm_target(dest_ptr, "xmm0");
                if !self.operand_is_reg_or_pending(&args[0])
                    && let Some(m) = self.evex_arg_mem(&args[0])
                {
                    self.state
                        .emit_fmt(format_args!("    vcvtph2ps {}, %{}", m, dst));
                } else {
                    let src = self.xmm_source(&args[0], "xmm1");
                    self.state
                        .emit_fmt(format_args!("    vcvtph2ps %{}, %{}", src, dst));
                }
                self.sse_store_dest(dest_ptr, dst);
            }
            IntrinsicOp::CvtPs2Ph128 => {
                let imm = self.simd_imm(&args[1]);
                let src = self.xmm_source(&args[0], "xmm1");
                let dst = self.xmm_target(dest_ptr, "xmm0");
                self.state
                    .emit_fmt(format_args!("    vcvtps2ph ${}, %{}, %{}", imm, src, dst));
                self.sse_store_dest(dest_ptr, dst);
            }
            _ => unreachable!("emit_f16c_128 called with non-F16C op {op:?}"),
        }
    }

    /// `vfmadd*/vfmsub*/vfnmadd*/vfnmsub*/vfmaddsub*/vfmsubadd*` 256-bit FMA3.
    fn emit_avx_fma_256(&mut self, dest_ptr: &Value, op: &IntrinsicOp, args: &[Operand]) {
        use IntrinsicOp::*;
        let inst = match op {
            FmaPs132v256 => "vfmadd132ps",
            FmaPs213v256 => "vfmadd213ps",
            FmaPs231v256 => "vfmadd231ps",
            FmaPd132v256 => "vfmadd132pd",
            FmaPd213v256 => "vfmadd213pd",
            FmaPd231v256 => "vfmadd231pd",
            FmsubPs132v256 => "vfmsub132ps",
            FnmaddPs132v256 => "vfnmadd132ps",
            FnmsubPs132v256 => "vfnmsub132ps",
            FmaddsubPs132v256 => "vfmaddsub132ps",
            FmsubaddPs132v256 => "vfmsubadd132ps",
            FmsubPd132v256 => "vfmsub132pd",
            FnmaddPd132v256 => "vfnmadd132pd",
            FnmsubPd132v256 => "vfnmsub132pd",
            FmaddsubPd132v256 => "vfmaddsub132pd",
            FmsubaddPd132v256 => "vfmsubadd132pd",
            _ => unreachable!(),
        };
        // SA-11: resolve (a, b, c) in operand order so unhomed operands keep
        // their canonical scratch roles (a->ymm0, b->ymm1, c->ymm2) while
        // deferred or homed operands stay in place without clobbering.
        let (a, b, c) = self.ymm_sources_3(&args[0], &args[1], &args[2]);
        let (rm, vvvv, tied) = match fma_role_order(inst) {
            FmaRoleOrder::RmBVvvvCDstA => (b, c, a),
            FmaRoleOrder::RmCVvvvADstB => (c, a, b),
            FmaRoleOrder::RmBVvvvADstC => (b, a, c),
        };
        let dst = self.ymm_tied_dest(dest_ptr, rm, vvvv, tied);
        self.state
            .emit_fmt(format_args!("    {} %{rm}, %{vvvv}, %{dst}", inst));
        self.avx_store_dest_from(dest_ptr, dst);
    }

    /// 256-bit AVX FP op dispatch (all shapes).
    pub(super) fn emit_avx_fp_256_op(
        &mut self,
        dest_ptr: &Value,
        op: &IntrinsicOp,
        args: &[Operand],
    ) {
        use IntrinsicOp::*;
        // Preserve a deferred vector result — and the register peephole that
        // lets the operand load be elided — when THIS op is the pending
        // value's cache-aware consumer. That is exactly the contract
        // `compute_vector_defer_values` establishes for back-to-back op
        // chains: the clamp idiom `vminps; vmaxps` must keep its intermediate
        // in %ymm0, not round-trip it through a stack slot.
        //
        // Flushing and invalidating unconditionally here defeated that for
        // every AVX FP 256-bit op, so `avx_fp_private` spent a store plus a
        // reload on each of its eight clamp stages.
        //
        // Soundness: `avx_load_arg_to` clears `pending_vec_store` on every
        // register path and flushes it before every memory path, so keeping
        // the store pending can never expose an unwritten slot.
        if !self.pending_vec_store_consumed_by(op, args) {
            self.flush_pending_vec_store_impl();
            // PRECISE invalidation, not the blanket `invalidate_vec_peephole`.
            //
            // Every path this family can take writes only the scratch pair
            // (%ymm0, and %ymm1 for the two-source forms) plus the
            // destination's OWN register -- and each of those paths records
            // that write immediately (`vec_claim_live_reg` /
            // `avx_store_dest_*`), which evicts the destination's bank on its
            // own. So the only banks this prologue has to retire are 0 and 1.
            //
            // Clearing every allocator claim here instead retired the
            // loop-invariant clamp bounds after their FIRST use, so the
            // constant was re-read from its stack slot on all eight iterations
            // while GCC and Clang kept it in a register for the whole body.
            self.state.invalidate_vec_scratch_peephole();
            self.state.vec_evict_bank("ymm0");
            self.state.vec_evict_bank("ymm1");
            self.state.vec_evict_bank("ymm2");
        }
        // binary 3-op
        let binary = |this: &mut Self, inst: &str, commutative: bool| {
            this.emit_avx_binary_256(dest_ptr, args, inst, commutative);
        };
        // unary
        let unary = |this: &mut Self, inst: &str| {
            let dst = this.ymm_target(dest_ptr, "ymm0");
            if !this.operand_is_reg_or_pending(&args[0])
                && let Some(m) = this.evex_arg_mem(&args[0])
            {
                this.state
                    .emit_fmt(format_args!("    {} {}, %{}", inst, m, dst));
            } else {
                let src = this.ymm_source(&args[0], "ymm0");
                this.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, src, dst));
            }
            this.avx_store_dest_from(dest_ptr, dst);
        };
        // Width-changing packed converts do NOT fit the ymm->ymm `unary`
        // helper: VCVTPS2PD/VCVTDQ2PD are 1:2 widening (VEX source is always
        // xmm: 4 floats -> 4 doubles), and VCVTPD2PS/VCVTPD2DQ/VCVTTPD2DQ are
        // 2:1 narrowing (VEX destination is always xmm: 4 doubles -> 4
        // floats/ints). Emitting the generic form produced
        // `vcvtps2pd %ymm0, %ymm0`, which the assembler rejects as an operand
        // size mismatch, so `_mm256_cvtps_pd` and its four siblings did not
        // compile at all.
        let widen = |this: &mut Self, inst: &str| {
            let dst = this.ymm_target(dest_ptr, "ymm0");
            if !this.operand_is_reg_or_pending(&args[0])
                && let Some(m) = this.evex_arg_mem(&args[0])
            {
                // A VEX widening convert's memory tuple is 16 bytes.
                this.state
                    .emit_fmt(format_args!("    {} {}, %{}", inst, m, dst));
            } else {
                let src = this.xmm_source(&args[0], "xmm0");
                this.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, src, dst));
            }
            this.avx_store_dest_from(dest_ptr, dst);
        };
        // Both VEX lengths narrow to XMM, so memory operands require the
        // AT&T y suffix to select a 256-bit source rather than an ambiguous
        // unsuffixed 128/256-bit tuple. Register sources encode their width.
        let narrow = |this: &mut Self, inst: &str| {
            let dst = this.xmm_target(dest_ptr, "xmm0");
            if !this.operand_is_reg_or_pending(&args[0])
                && let Some(m) = this.evex_arg_mem(&args[0])
            {
                this.state
                    .emit_fmt(format_args!("    {}y {}, %{}", inst, m, dst));
            } else {
                let src = this.ymm_source(&args[0], "ymm0");
                this.state
                    .emit_fmt(format_args!("    {} %{}, %{}", inst, src, dst));
            }
            this.sse_store_dest(dest_ptr, dst);
        };
        match op {
            DivPs256 => binary(self, "vdivps", false),
            // MIN/MAX select the second operand for NaNs and equal zeros.
            // Memory folding must not commute their operands.
            MinPs256 => binary(self, "vminps", false),
            MaxPs256 => binary(self, "vmaxps", false),
            DivPd256 => binary(self, "vdivpd", false),
            MinPd256 => binary(self, "vminpd", false),
            MaxPd256 => binary(self, "vmaxpd", false),
            SqrtPs256 => unary(self, "vsqrtps"),
            SqrtPd256 => unary(self, "vsqrtpd"),
            HaddPs256 => binary(self, "vhaddps", false),
            HsubPs256 => binary(self, "vhsubps", false),
            AddsubPs256 => binary(self, "vaddsubps", false),
            AddsubPd256 => binary(self, "vaddsubpd", false),
            RcpPs256 => unary(self, "vrcpps"),
            RsqrtPs256 => unary(self, "vrsqrtps"),
            // The 256-bit unpack family previously had NO arm here: the ops
            // were routed to this dispatcher but silently emitted nothing,
            // leaving the result alloca uninitialized (garbage output for
            // _mm256_unpacklo/hi_ps/_pd).
            UnpcklPs256 => binary(self, "vunpcklps", false),
            UnpckhPs256 => binary(self, "vunpckhps", false),
            UnpcklPd256 => binary(self, "vunpcklpd", false),
            UnpckhPd256 => binary(self, "vunpckhpd", false),
            // Variable-index permute: vpermilps/vpermilpd %idx, %src, %dst.
            VpermilvarPs256 => binary(self, "vpermilps", false),
            VpermilvarPd256 => binary(self, "vpermilpd", false),
            CvtPs2Ep32_256 => unary(self, "vcvtps2dq"),
            CvtEp32ToPs256 => unary(self, "vcvtdq2ps"),
            CvttPs2Ep32_256 => unary(self, "vcvttps2dq"),
            CvtPs2Pd256 => widen(self, "vcvtps2pd"),
            // VCVTPH2PS: xmm (four halves, low 64 bits read) -> ymm; the
            // widening memory form reads the 16-byte source home.
            CvtPh2Ps256 => widen(self, "vcvtph2ps"),
            // VCVTPS2PH: imm8 rounding control, ymm source (register only:
            // the memory form is the destination), xmm destination.
            CvtPs2Ph256 => {
                let imm = self.simd_imm(&args[1]);
                let src = self.ymm_source(&args[0], "ymm0");
                let dst = self.xmm_target(dest_ptr, "xmm0");
                self.state
                    .emit_fmt(format_args!("    vcvtps2ph ${}, %{}, %{}", imm, src, dst));
                self.sse_store_dest(dest_ptr, dst);
            }
            CvtEp32ToPd256 => widen(self, "vcvtdq2pd"),
            CvtPd2Ps256 => narrow(self, "vcvtpd2ps"),
            CvtPd2Ep32_256 => narrow(self, "vcvtpd2dq"),
            CvttPd2Ep32_256 => narrow(self, "vcvttpd2dq"),
            // vdpps: two independent 128-bit dot products selected by imm.
            DpPs256 => self.emit_avx_dpps_256(dest_ptr, args),
            // 128-bit variable-index permutes (xmm): idx in arg 1.
            VpermilvarPs128 => self.emit_avx_vpermilvar_128(dest_ptr, args, "vpermilps"),
            VpermilvarPd128 => self.emit_avx_vpermilvar_128(dest_ptr, args, "vpermilpd"),
            // 3-op with imm: vcmpps/vcmppd/vshufps/vshufpd/vblendps/vblendpd (a, b, imm)
            CmpPs256 | CmpPd256 | ShufPs256 | ShufPd256 | BlendPs256 | BlendPd256 => {
                let inst = match op {
                    CmpPs256 => "vcmpps",
                    CmpPd256 => "vcmppd",
                    ShufPs256 => "vshufps",
                    ShufPd256 => "vshufpd",
                    BlendPs256 => "vblendps",
                    BlendPd256 => "vblendpd",
                    _ => unreachable!(),
                };
                let imm = self.simd_imm(&args[2]);
                let (a, b) = self.ymm_sources_2(&args[0], &args[1]);
                let dst = self.ymm_target(dest_ptr, "ymm0");
                self.state.emit_fmt(format_args!(
                    "    {} ${}, %{}, %{}, %{}",
                    inst, imm, b, a, dst
                ));
                self.avx_store_dest_from(dest_ptr, dst);
            }
            // 2-op with imm: vroundps/vroundpd/vpermilps (a, imm)
            RoundPs256 | RoundPd256 | VpermilPs256 | VpermilPd256 => {
                let inst = match op {
                    RoundPs256 => "vroundps",
                    RoundPd256 => "vroundpd",
                    VpermilPs256 => "vpermilps",
                    VpermilPd256 => "vpermilpd",
                    _ => unreachable!(),
                };
                let imm = self.simd_imm(&args[1]);
                let dst = self.ymm_target(dest_ptr, "ymm0");
                if !self.operand_is_reg_or_pending(&args[0])
                    && let Some(m) = self.evex_arg_mem(&args[0])
                {
                    self.state
                        .emit_fmt(format_args!("    {} ${}, {}, %{}", inst, imm, m, dst));
                } else {
                    let src = self.ymm_source(&args[0], "ymm0");
                    self.state
                        .emit_fmt(format_args!("    {} ${}, %{}, %{}", inst, imm, src, dst));
                }
                self.avx_store_dest_from(dest_ptr, dst);
            }
            // vperm2f128 (a, b, imm)
            Vperm2f128 => {
                let imm = self.simd_imm(&args[2]);
                let (a, b) = self.ymm_sources_2(&args[0], &args[1]);
                let dst = self.ymm_target(dest_ptr, "ymm0");
                self.state.emit_fmt(format_args!(
                    "    vperm2f128 ${}, %{}, %{}, %{}",
                    imm, b, a, dst
                ));
                self.avx_store_dest_from(dest_ptr, dst);
            }
            // vinsertf128 (a, b, imm) — b is 128-bit
            Vinsertf128 => {
                let imm = self.simd_imm(&args[2]);
                let ins_pending = matches!(&args[1], Operand::Value(v)
                    if self.xmm_assigned(v.0).is_none()
                        && self.state.pending_vec_store.map(|(p, _, _)| p) == Some(v.0));
                let (a, b) = if ins_pending {
                    let b = self.xmm_source(&args[1], "xmm1");
                    let a = self.ymm_source(&args[0], if b == "xmm0" { "ymm1" } else { "ymm0" });
                    (a, b)
                } else {
                    let a = self.ymm_source(&args[0], "ymm0");
                    let b = self.xmm_source(&args[1], if a == "ymm1" { "xmm0" } else { "xmm1" });
                    (a, b)
                };
                let dst = self.ymm_target(dest_ptr, "ymm0");
                self.state.emit_fmt(format_args!(
                    "    vinsertf128 ${}, %{}, %{}, %{}",
                    imm, b, a, dst
                ));
                self.avx_store_dest_from(dest_ptr, dst);
            }
            // vextractf128 (a, imm) -> xmm
            Vextractf128 => {
                let imm = self.simd_imm(&args[1]);
                let src = self.ymm_source(&args[0], "ymm0");
                let dst = self.xmm_target(dest_ptr, "xmm0");
                self.state.emit_fmt(format_args!(
                    "    vextractf128 ${}, %{}, %{}",
                    imm, src, dst
                ));
                self.sse_store_dest(dest_ptr, dst);
            }
            // vbroadcastss/vbroadcastsd (a) — src xmm or mem
            Vbroadcastss | Vbroadcastsd => {
                let inst = if matches!(op, Vbroadcastss) {
                    "vbroadcastss"
                } else {
                    "vbroadcastsd"
                };
                let dst = self.ymm_target(dest_ptr, "ymm0");
                let f64_lane = matches!(op, Vbroadcastsd);
                if let Some(held) = self.state.vec_live_ymm(simd_value_id(&args[0])) {
                    let xmm = held.replacen("ymm", "xmm", 1);
                    self.emit_vbroadcast_xmm_to_ymm(f64_lane, &xmm, dst);
                } else if !self.operand_is_reg_or_pending(&args[0])
                    && let Some(m) = self.evex_arg_mem(&args[0])
                {
                    self.state
                        .emit_fmt(format_args!("    {} {}, %{}", inst, m, dst));
                } else {
                    let src = self.xmm_source(&args[0], "xmm1");
                    self.emit_vbroadcast_xmm_to_ymm(f64_lane, src, dst);
                }
                self.avx_store_dest_from(dest_ptr, dst);
            }
            // vblendvps/vblendvpd: operands (mask, a, b): mask, b(src2), a(src1,dst)
            BlendvPs256 | BlendvPd256 => {
                let inst = if matches!(op, BlendvPs256) {
                    "vblendvps"
                } else {
                    "vblendvpd"
                };
                // AT&T operand order: %mask (is4), %src2, %src1, %dst.
                let (mask, a, b) = self.ymm_sources_3(&args[0], &args[1], &args[2]);
                let dst = self.ymm_target(dest_ptr, "ymm0");
                if self
                    .state
                    .pending_vec_store
                    .is_some_and(|(_, r, _)| r == dst)
                {
                    self.flush_pending_vec_store_impl();
                }
                self.state.emit_fmt(format_args!(
                    "    {} %{}, %{}, %{}, %{}",
                    inst, mask, b, a, dst
                ));
                self.avx_store_dest_from(dest_ptr, dst);
            }
            // FMA 256 (a, b, c)
            FmaPs132v256 | FmaPs213v256 | FmaPs231v256 | FmaPd132v256 | FmaPd213v256
            | FmaPd231v256 | FmsubPs132v256 | FnmaddPs132v256 | FnmsubPs132v256
            | FmaddsubPs132v256 | FmsubaddPs132v256 | FmsubPd132v256 | FnmaddPd132v256
            | FnmsubPd132v256 | FmaddsubPd132v256 | FmsubaddPd132v256 => {
                self.emit_avx_fma_256(dest_ptr, op, args);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod avx_fp_order_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::backend::state::PendingVecMemfold;
    use crate::ir::reexports::IrConst;

    #[test]
    fn avx_minmax_never_commute_left_memory_but_keep_right_memory_folding() {
        for (op, mnemonic) in [
            (IntrinsicOp::MinPs256, "vminps"),
            (IntrinsicOp::MaxPs256, "vmaxps"),
            (IntrinsicOp::MinPd256, "vminpd"),
            (IntrinsicOp::MaxPd256, "vmaxpd"),
        ] {
            for folded in [0, 1] {
                let mut cg = X86Codegen::new();
                cg.reg_assignments.insert(0, PhysReg(24)); // ymm6
                cg.reg_assignments.insert(1, PhysReg(23)); // ymm5
                cg.reg_assignments.insert(2, PhysReg(25)); // ymm7
                cg.state.vector_values.extend([0, 1, 2]);
                cg.state.pending_vec_memfold = Some(PendingVecMemfold {
                    val: folded,
                    mem: "(%rdi)".to_string(),
                    mnemonic: "vmovdqu",
                    width: 32,
                });
                cg.emit_avx_fp_256_op(
                    &Value(2),
                    &op,
                    &[Operand::Value(Value(0)), Operand::Value(Value(1))],
                );
                let out = &cg.state.out.buf;
                assert!(out.contains(mnemonic), "{op:?}: {out}");
                if folded == 0 {
                    assert!(
                        !out.contains(&format!("{mnemonic} (%rdi), %ymm5")),
                        "NaN/signed-zero operand order was reversed: {out}"
                    );
                    assert!(out.contains("vmovdqu (%rdi)"), "{out}");
                } else {
                    assert!(
                        out.contains(&format!("{mnemonic} (%rdi), %ymm6")),
                        "safe right-operand memory fold was lost: {out}"
                    );
                }
                assert!(cg.state.pending_vec_memfold.is_none(), "{out}");
            }
        }
    }

    /// Bare codegen with values 0/1/2 homed in YMM registers, matching the
    /// shape `emit_avx_fp_256_op` sees from the real pipeline.
    fn codegen_with_homes() -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, PhysReg(24)); // ymm6
        cg.reg_assignments.insert(1, PhysReg(23)); // ymm5
        cg.reg_assignments.insert(2, PhysReg(25)); // ymm7
        cg.state.vector_values.extend([0, 1, 2]);
        cg
    }

    /// A back-to-back AVX FP 256-bit op chain must keep its intermediate in
    /// the scratch register rather than round-tripping it through the slot.
    ///
    /// `emit_avx_fp_256_op` used to flush the pending store and invalidate the
    /// register peephole unconditionally on entry, so the clamp idiom
    /// `vminps; vmaxps` paid a store plus a reload on every stage. Eight such
    /// stages made `avx_fp_private` 16.9x slower than the fastest reference.
    #[test]
    fn avx_fp_256_op_keeps_a_deferred_result_for_its_consumer() {
        let mut cg = codegen_with_homes();
        // Value 0 is the intermediate: its slot store is still pending and
        // %ymm0 still holds it.
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        cg.state.vec_last_store_val = Some(0);
        cg.state.vec_last_store_reg = true;
        cg.state.vec_last_store_reg_name = Some("ymm0");
        cg.emit_avx_fp_256_op(
            &Value(2),
            &IntrinsicOp::MaxPs256,
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        let out = &cg.state.out.buf;
        assert!(
            out.contains("vmaxps"),
            "the op must still be emitted: {out}"
        );
        assert!(
            !out.contains("vmovdqu %ymm0, (%rax)"),
            "the pending store was flushed even though this op consumes the \
             value; the intermediate must stay in %ymm0: {out}"
        );
        assert!(
            !out.contains("(%rax), %ymm0"),
            "the operand was reloaded from the never-written slot: {out}"
        );
    }

    /// The mirror image: when the op does NOT read the pending value, the
    /// store MUST still be flushed. Keeping it would leave the slot unwritten
    /// for whatever reads it next.
    #[test]
    fn avx_fp_256_op_flushes_a_deferred_result_it_does_not_consume() {
        let mut cg = codegen_with_homes();
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        cg.state.vec_last_store_val = Some(0);
        cg.state.vec_last_store_reg = true;
        cg.state.vec_last_store_reg_name = Some("ymm0");
        // Neither operand is the pending value 0.
        cg.emit_avx_fp_256_op(
            &Value(2),
            &IntrinsicOp::MaxPs256,
            &[Operand::Value(Value(1)), Operand::Value(Value(1))],
        );
        assert!(
            cg.state.pending_vec_store.is_none(),
            "an unrelated op must flush the pending store"
        );
        assert!(
            cg.state.out.buf.contains("vmovdqu %ymm0, (%rax)"),
            "the deferred value must be committed to its slot: {}",
            cg.state.out.buf
        );
    }

    /// `pending_vec_store_consumed_by` is the single predicate shared by the
    /// generic lazy-flush service and the AVX FP entry check. Pin the classes
    /// that matter: a plain elementwise consumer, a non-consumer, a raw
    /// reader, and an op that writes through its args.
    #[test]
    fn pending_vec_store_consumed_by_classifies_consumers() {
        let mut cg = codegen_with_homes();
        cg.state.pending_vec_store = Some((0, "ymm0", true));

        // Elementwise op reading the value: kept.
        assert!(
            cg.pending_vec_store_consumed_by(
                &IntrinsicOp::MaxPs256,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))]
            ),
            "MaxPs256 reads the value as a whole vector operand"
        );
        // A different value: not a consumer.
        assert!(
            !cg.pending_vec_store_consumed_by(
                &IntrinsicOp::MaxPs256,
                &[Operand::Value(Value(1)), Operand::Value(Value(2))]
            ),
            "the pending value is not among the operands"
        );
        // A raw reader reads the slot's bytes, so the store must be flushed.
        assert!(
            !cg.pending_vec_store_consumed_by(
                &IntrinsicOp::VecLoadF32x8,
                &[
                    Operand::Value(Value(0)),
                    Operand::Const(crate::ir::constants::IrConst::I64(0))
                ]
            ),
            "VecLoadF32x8 is a raw reader: the slot must be written first"
        );
        // `VecStoreF32x8` writes through args, so its datum and address both
        // sit in `args`. Its emitter clears the deferral on every path where
        // the datum is the pending value, so a pending DATUM is consumed.
        assert!(
            cg.pending_vec_store_consumed_by(
                &IntrinsicOp::VecStoreF32x8,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))]
            ),
            "a pending datum is consumed by its own whole-vector store"
        );
        // A pending ADDRESS is not consumed: the store must flush first.
        assert!(
            !cg.pending_vec_store_consumed_by(
                &IntrinsicOp::VecStoreF32x8,
                &[Operand::Value(Value(1)), Operand::Value(Value(0))]
            ),
            "a pending address is refused"
        );
        // Pending in both positions: refused, the conservative flush stays.
        assert!(
            !cg.pending_vec_store_consumed_by(
                &IntrinsicOp::VecStoreF32x8,
                &[Operand::Value(Value(0)), Operand::Value(Value(0))]
            ),
            "a value in both datum and address position is refused"
        );
        // The 128-bit store is outside this rule and stays refused.
        assert!(
            !cg.pending_vec_store_consumed_by(
                &IntrinsicOp::VecStoreF32x4,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))]
            ),
            "VecStoreF32x4 keeps the conservative flush"
        );
        // No pending store at all: not a consumer.
        cg.state.pending_vec_store = None;
        assert!(
            !cg.pending_vec_store_consumed_by(&IntrinsicOp::MaxPs256, &[Operand::Value(Value(0))])
        );
    }

    /// A value whose slot store is still pending has NOT been written to its
    /// slot, so folding it as a memory operand requires committing that store
    /// first.
    ///
    /// Regression: keeping a pending store alive across `emit_avx_fp_256_op`
    /// (so `vminps; vmaxps` keeps its intermediate in %ymm0) made the `widen`
    /// and `unary` arms fold such a value through `evex_arg_mem`, which read
    /// the never-written slot. `_mm256_cvtps_pd` and `_mm256_cvtepi32_pd`
    /// returned zeros — caught by tests/intrinsics/cases/t256_fp.c via CI.
    #[test]
    fn evex_arg_mem_commits_a_pending_store_before_folding_it() {
        let mut cg = codegen_with_homes();
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        let _ = cg.evex_arg_mem(&Operand::Value(Value(0)));
        assert!(
            cg.state.pending_vec_store.is_none(),
            "the pending store must be committed before the slot can be read"
        );
        assert!(
            cg.state.out.buf.contains("vmovdqu %ymm0"),
            "the committed value must actually be written: {}",
            cg.state.out.buf
        );
        // A DIFFERENT value must not be flushed: the guard is value-specific.
        let mut cg = codegen_with_homes();
        cg.state.pending_vec_store = Some((7, "ymm0", true));
        let _ = cg.evex_arg_mem(&Operand::Value(Value(0)));
        assert!(
            cg.state.pending_vec_store.is_some(),
            "an unrelated value must not trigger the flush"
        );
        assert!(
            !cg.state.out.buf.contains("vmovdqu %ymm0"),
            "an unrelated value must not be written: {}",
            cg.state.out.buf
        );
    }

    /// The end-to-end shape the guard protects: a width-changing convert whose
    /// operand is a deferred 256-bit result must not read the slot.
    #[test]
    fn widening_convert_of_a_deferred_operand_does_not_read_the_slot() {
        let mut cg = codegen_with_homes();
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        cg.state.vec_last_store_val = Some(0);
        cg.state.vec_last_store_reg = true;
        cg.state.vec_last_store_reg_name = Some("ymm0");
        // CvtPs2Pd256 is the `widen` arm: it reads args[0]'s LOW 128 bits.
        cg.emit_avx_fp_256_op(
            &Value(2),
            &IntrinsicOp::CvtPs2Pd256,
            &[Operand::Value(Value(0))],
        );
        let out = &cg.state.out.buf;
        assert!(
            out.contains("vcvtps2pd"),
            "the convert must still be emitted: {out}"
        );
        // A folded memory operand would be `vcvtps2pd <mem>, %ymmN`; the only
        // sound form here reads the deferred register `%xmm0` directly into
        // `%ymm7` (the destination's assigned home) with no slot flush/read.
        assert!(
            out.contains("vcvtps2pd %xmm0, %ymm7"),
            "the convert must read the deferred value from the register directly \
             into the destination home, not from its never-written slot: {out}"
        );
        assert!(
            !out.contains("(%rax)") && !out.contains("(%rbp)"),
            "the deferred operand must not be flushed or read from memory: {out}"
        );
    }

    /// A 256-bit FMA3 op whose `vvvv` operand sits deferred in `%ymm0` must
    /// place `rm` and the tied destination in disjoint scratch registers so
    /// loading the tied operand never clobbers `%ymm0`.
    #[test]
    fn avx_fma_256_does_not_clobber_deferred_vvvv_in_ymm0() {
        use crate::backend::state::StackSlot;
        let mut cg = X86Codegen::new();
        cg.state.vector_values.extend([0, 1, 2, 3]);
        cg.state.value_locations.insert(0, StackSlot(-32));
        cg.state.value_locations.insert(1, StackSlot(-64));
        cg.state.value_locations.insert(2, StackSlot(-96));
        cg.state.value_locations.insert(3, StackSlot(-128));
        cg.state.pending_vec_store = Some((2, "ymm0", true));
        cg.state.vec_last_store_val = Some(2);
        cg.state.vec_last_store_reg = true;
        cg.state.vec_last_store_reg_name = Some("ymm0");
        cg.emit_avx_fma_256(
            &Value(3),
            &IntrinsicOp::FmsubPs132v256,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(2)),
            ],
        );
        let out = &cg.state.out.buf;
        assert!(
            out.contains("vfmsub132ps %ymm2, %ymm0, %ymm1"),
            "tied operand must not overwrite deferred vvvv in %ymm0: {out}"
        );
        assert!(
            !out.contains("-96(%rbp)"),
            "deferred operand must not be flushed or reloaded from memory: {out}"
        );
    }

    /// When the destination's assigned YMM home aliases `vvvv` (or `rm`),
    /// `emit_avx_fma_256` must stage the tied operand in a disjoint scratch
    /// register before writing back so `vvvv`/`rm` is not clobbered.
    #[test]
    fn avx_fma_256_does_not_clobber_homed_vvvv_matching_dest() {
        let mut cg = X86Codegen::new();
        cg.state.vector_values.extend([0, 1, 2, 3]);
        cg.reg_assignments.insert(0, PhysReg(21)); // ymm3 (a / tied)
        cg.reg_assignments.insert(1, PhysReg(22)); // ymm4 (b / rm)
        cg.reg_assignments.insert(2, PhysReg(23)); // ymm5 (c / vvvv)
        cg.reg_assignments.insert(3, PhysReg(23)); // ymm5 (dest aliases c)
        cg.emit_avx_fma_256(
            &Value(3),
            &IntrinsicOp::FmsubPd132v256,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(2)),
            ],
        );
        let out = &cg.state.out.buf;
        assert!(
            out.contains("vmovdqa %ymm3, %ymm0")
                && out.contains("vfmsub132pd %ymm4, %ymm5, %ymm0")
                && out.contains("vmovdqa %ymm0, %ymm5"),
            "dest aliasing vvvv must stage through scratch before writing back: {out}"
        );
    }

    /// Resolving identical deferred operands via `ymm_sources_2` must consume
    /// the pending store once and return the same register for both sides.
    #[test]
    fn ymm_sources_2_reuses_register_for_identical_deferred_operands() {
        let mut cg = X86Codegen::new();
        cg.state.vector_values.insert(0);
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        let (r0, r1) = cg.ymm_sources_2(&Operand::Value(Value(0)), &Operand::Value(Value(0)));
        assert_eq!((r0, r1), ("ymm0", "ymm0"));
        assert!(
            cg.state.out.buf.is_empty(),
            "duplicate deferred operand must not reload from an unwritten slot: {}",
            cg.state.out.buf
        );
    }

    /// Committing a scratch-staged result into a different YMM home (or
    /// deferring it in a scratch bank) MUST evict any previous value's claim
    /// on that scratch bank so later reads reload from memory instead of
    /// reading the clobbered register.
    #[test]
    fn avx_store_dest_from_evicts_clobbered_scratch_bank() {
        use crate::backend::state::StackSlot;
        let mut cg = X86Codegen::new();
        cg.state.vector_values.extend([0, 1, 2]);
        cg.state.value_locations.insert(0, StackSlot(-32));
        cg.state.value_locations.insert(2, StackSlot(-64));
        cg.reg_assignments.insert(1, PhysReg(22)); // ymm4

        // Homed destination staged through scratch %ymm0 must evict value 0.
        cg.state.vec_claim_live_reg(0, "ymm0");
        cg.avx_store_dest_from(&Value(1), "ymm0");
        assert!(
            cg.state.vec_live_ymm(0).is_none(),
            "homed commit from scratch %ymm0 must evict prior claim on %ymm0"
        );
        assert_eq!(cg.state.vec_live_ymm(1), Some("ymm4"));

        // Deferred destination in scratch %ymm0 must also evict prior claim.
        cg.state.vec_claim_live_reg(0, "ymm0");
        cg.state.vector_defer_values.insert(2);
        cg.avx_store_dest_from(&Value(2), "ymm0");
        assert!(
            cg.state.vec_live_ymm(0).is_none(),
            "deferred commit in scratch %ymm0 must evict prior claim on %ymm0"
        );
    }

    /// A fresh load into a ZMM bank MUST evict every OTHER value's stale
    /// `vec_live_regs` claim.  Regression measured on the 485-case three-way
    /// matrix: `rt_eq_w512_epi8` returned all-ones because operand B's
    /// `%zmm0` claim survived the load of operand A into `%zmm0`, so the
    /// second resolver copied the clobbered register as operand B.
    /// `sse_load_arg`/`avx_load_arg_to` already did this; the EVEX loader did
    /// not.  Both load paths (direct slot and `(%rax)` fallback) are pinned.
    #[test]
    fn evex_load_arg_to_evicts_stale_bank_claims() {
        for stale_bank in ["zmm0", "ymm0", "xmm0"] {
            let mut cg = X86Codegen::new();
            cg.state.vec_live_regs.insert(7, stale_bank);
            cg.evex_load_arg_to(&Operand::Const(IrConst::I64(0)), "zmm0");
            let out = cg.state.out.buf.clone();
            assert!(
                !cg.state.vec_live_regs.contains_key(&7),
                "a stale {stale_bank} claim survived a fresh %zmm0 load: {:?}\n{out}",
                cg.state.vec_live_regs
            );
            assert!(
                out.contains("vmovdqu64 (%rax), %zmm0"),
                "the fallback load must still be emitted: {out}"
            );
        }
        // A claim on a DIFFERENT physical bank must survive: `vector_reg_bank`
        // keys on the register NUMBER, so xmm0/ymm0/zmm0 share bank 0 and
        // zmm3 is bank 3.
        let mut cg = X86Codegen::new();
        cg.state.vec_live_regs.insert(7, "zmm3");
        cg.evex_load_arg_to(&Operand::Const(IrConst::I64(0)), "zmm0");
        assert!(
            cg.state.vec_live_regs.get(&7) == Some(&"zmm3"),
            "an unrelated bank must not be evicted"
        );
    }
}

#[cfg(test)]
mod mask_cmp_global_mem_tests {
    use super::*;
    use crate::backend::state::{CodegenState, PendingVecMemfold};
    use crate::common::types::IrType;
    use crate::ir::reexports::{BasicBlock, BlockId, IrFunction, Terminator};

    /// A function whose Value(0) has exactly one `GlobalAddr` definition.
    /// `current_func` is a raw pointer kept alive by the returned IrFunction,
    /// so the fixture must outlive every use of the codegen object.
    fn func_with_global(name: &str, duplicate: bool) -> IrFunction {
        let mut f = IrFunction::new("g".into(), IrType::I64, vec![], false);
        let mut insts = vec![Instruction::GlobalAddr {
            dest: Value(0),
            name: name.into(),
        }];
        if duplicate {
            insts.push(Instruction::GlobalAddr {
                dest: Value(0),
                name: name.into(),
            });
        }
        f.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: insts,
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        f.next_value_id = 4;
        f
    }

    fn cg_with(func: &IrFunction) -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.set_current_function(func);
        cg
    }

    fn arg() -> Operand {
        Operand::Value(Value(0))
    }

    fn pending_memfold() -> PendingVecMemfold {
        PendingVecMemfold {
            val: 3,
            mem: "(%rdi)".into(),
            mnemonic: "vmovdqu",
            width: 32,
        }
    }

    #[test]
    fn accepts_only_a_unique_plain_global_address() {
        let f = func_with_global("A", false);
        let cg = cg_with(&f);
        assert_eq!(cg.mask_cmp_global_mem(&arg()), Some("A(%rip)".into()));
        // A constant operand has no address proof at all.
        assert_eq!(
            cg.mask_cmp_global_mem(&Operand::Const(IrConst::I64(0))),
            None
        );
    }

    /// Every gate below is a NEGATIVE test paired with the positive above.
    /// Each one corresponds to a way a compiler engineer could turn the
    /// optimization into a miscompile or a broken assembly operand.
    #[test]
    fn refuses_every_unsafe_or_uncommitted_shape() {
        // TLS is addressed through a descriptor, not a plain RIP-relative
        // data symbol; `A(%rip)` would read the wrong object.
        let f = func_with_global("A", false);
        let mut cg = cg_with(&f);
        cg.state.tls_symbols.insert("A".into());
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "TLS");

        // Full PIC / weak-extern data goes through the GOT.  A GOTPCREL
        // operand is a POINTER, not the object's bytes, so it cannot be an
        // EVEX src2.
        let mut cg = cg_with(&f);
        cg.state.pic_mode = true;
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "PIC/GOT");
        let mut cg = cg_with(&f);
        cg.state.pie_mode = true;
        cg.state.weak_extern_symbols.insert("A".into());
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "PIE weak extern");

        // Versioned symbol names carry an `@` that must not be emitted raw.
        let vf = func_with_global("A@GLIBC_2.2.5", false);
        let cg = cg_with(&vf);
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "versioned symbol");

        // Register-held values must go through the ordinary register path.
        let mut cg = cg_with(&f);
        cg.state.vec_live_regs.insert(0, "xmm0");
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "register-held");

        // ANY outstanding deferred write is invisible to the IR alias proof.
        let mut cg = cg_with(&f);
        cg.state.pending_vec_store = Some((3, "ymm0", true));
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "pending store");
        let mut cg = cg_with(&f);
        cg.state.pending_vec_memfold = Some(pending_memfold());
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "pending memfold");

        // An ambiguous (multi-def) value has no unique producer proof.
        let dup = func_with_global("A", true);
        let cg = cg_with(&dup);
        assert_eq!(cg.mask_cmp_global_mem(&arg()), None, "ambiguous definition");

        // A value that is not a GlobalAddr at all.
        let mut other = IrFunction::new("g".into(), IrType::I64, vec![], false);
        other.blocks.push(BasicBlock {
            label: BlockId(0),
            instructions: vec![Instruction::Copy {
                dest: Value(0),
                src: Operand::Const(IrConst::I64(0)),
            }],
            terminator: Terminator::Return(None),
            source_spans: vec![],
            source_inline_ids: Vec::new(),
        });
        other.next_value_id = 4;
        let cg = cg_with(&other);
        assert_eq!(
            cg.mask_cmp_global_mem(&arg()),
            None,
            "non-global definition"
        );
    }

    /// Width-exact UNALIGNED mnemonics: a 64-byte operand loaded through a
    /// 16-byte mnemonic would silently truncate.  `vzeroupper` obligation is
    /// armed only for 256/512, matching `avx_load_arg_to`.
    #[test]
    fn global_load_uses_width_exact_mnemonics_and_evicts_the_whole_bank() {
        for (reg, mnemonic, dirty) in [
            ("xmm0", "movdqu", false),
            ("ymm0", "vmovdqu", true),
            ("zmm0", "vmovdqu64", true),
        ] {
            let f = func_with_global("A", false);
            let mut cg = cg_with(&f);
            // Two stale claims on bank 0 and one unrelated claim on bank 3.
            cg.state.vec_live_regs.insert(1, "xmm0");
            cg.state.vec_live_regs.insert(2, "ymm0");
            cg.state.vec_live_regs.insert(3, "zmm3");
            assert!(cg.emit_mask_cmp_global_load(&arg(), reg), "{reg}");
            let out = &cg.state.out.buf;
            assert!(
                out.contains(&format!("{mnemonic} A(%rip), %{reg}")),
                "{reg}: {out}"
            );
            assert_eq!(
                crate::backend::x86_vzeroupper::writes_wide_register(out),
                dirty,
                "{reg}: {out}"
            );
            assert_eq!(
                cg.state.vec_live_regs.len(),
                1,
                "{reg}: stale bank-0 claims survived the clobber"
            );
            assert_eq!(
                cg.state.vec_live_regs.get(&3),
                Some(&"zmm3"),
                "{reg}: unrelated bank was evicted"
            );
        }
    }

    /// The loader must be a pure predicate: on refusal it emits NOTHING, so
    /// the ordinary `simd_load_arg_to` fallback owns the register.
    #[test]
    fn global_load_refusal_emits_nothing() {
        let f = func_with_global("A", false);
        let mut cg = cg_with(&f);
        cg.state.tls_symbols.insert("A".into());
        assert!(!cg.emit_mask_cmp_global_load(&arg(), "xmm0"));
        assert!(cg.state.out.buf.is_empty(), "{}", cg.state.out.buf);
    }

    /// `vec_evict_bank` must drop EVERY claim on the register's physical
    /// bank, and only that bank (no `u32::MAX` sentinel needed).
    #[test]
    fn bank_eviction_is_exact_and_needs_no_sentinel() {
        let mut state = CodegenState::new();
        state.vec_live_regs.insert(u32::MAX, "xmm0");
        state.vec_live_regs.insert(1, "ymm0");
        state.vec_live_regs.insert(2, "zmm0");
        state.vec_live_regs.insert(3, "zmm3");
        state.vec_evict_bank("zmm0");
        assert_eq!(state.vec_live_regs.len(), 1, "u32::MAX must NOT survive");
        assert_eq!(state.vec_live_regs.get(&3), Some(&"zmm3"));
    }
}

#[cfg(test)]
mod test_fixtures {
    use super::*;
    use crate::backend::state::StackSlot;

    /// Home a vector value at `-32(%rbp)` and give it ONE use.
    ///
    /// Why both halves matter: `value_locations` alone is not enough -- a
    /// destination with zero uses is dead code that `emit_simd_op` skips
    /// entirely, which makes every assertion about the emitted text vacuous
    /// (an empty `out`), and the vector loaders need a materialised operand.
    /// `value_use_counts = vec![1; 10]` covers ids 0..9, so id 9 may be used
    /// as a destination as well as id 0 as a source.
    ///
    /// One definition shared by every fixture that needs it: the SA-11 and
    /// blendv tests previously could not see the copy that lived inside
    /// `simd_operand_role_and_upper_state_tests`, which is a compile error
    /// (`cannot find function slot_vector`), not a silent skip.
    pub(super) fn slot_vector(cg: &mut X86Codegen, id: u32) {
        cg.state.value_locations.insert(id, StackSlot(-32));
        cg.state.vector_values.insert(id);
        cg.state.value_use_counts = vec![1; 10];
    }
}

#[cfg(test)]
mod mask_compare_kmov_tests {
    use super::*;
    use crate::ir::intrinsics::IntrinsicOp as O;

    /// Exhaustive parity: every one of the 24 mask-compare opcodes at its
    /// three widths must select the narrowest move that still covers KL, and
    /// `mask_compare_vector_width` must agree with the emitter's register
    /// class.  A wrong lane count would truncate the returned mask, which the
    /// 485-case three-way oracle catches; this test pins the *reason*.
    #[test]
    fn every_opcode_and_width_selects_a_covering_kmov() {
        let ops = [
            O::CmpeqEpu8Mask128,
            O::CmpEpi8Mask128,
            O::CmpeqEpu8Mask256,
            O::CmpEpi8Mask256,
            O::CmpeqEpu8Mask512,
            O::CmpEpi8Mask512,
            O::CmpeqEpu16Mask512,
            O::CmpEpu16Mask128,
            O::CmpEpu16Mask256,
            O::CmpEpi16Mask512,
            O::CmpEpi16Mask128,
            O::CmpEpi16Mask256,
            O::CmpeqEpu32Mask512,
            O::CmpEpu32Mask128,
            O::CmpEpu32Mask256,
            O::CmpEpi32Mask512,
            O::CmpEpi32Mask128,
            O::CmpEpi32Mask256,
            O::CmpeqEpu64Mask512,
            O::CmpEpu64Mask128,
            O::CmpEpu64Mask256,
            O::CmpEpi64Mask512,
            O::CmpEpi64Mask128,
            O::CmpEpi64Mask256,
        ];
        for op in ops {
            let bytes = op
                .mask_compare_vector_width()
                .expect("every mask-compare opcode has a width");
            // Independently derive the mnemonic from the emitter's own table.
            let inst = match op {
                O::CmpeqEpu8Mask128
                | O::CmpeqEpu8Mask256
                | O::CmpeqEpu8Mask512
                | O::CmpEpu8Mask128
                | O::CmpEpu8Mask256
                | O::CmpEpu8Mask512 => "vpcmpub",
                O::CmpEpi8Mask128 | O::CmpEpi8Mask256 | O::CmpEpi8Mask512 => "vpcmpb",
                O::CmpeqEpu16Mask512 | O::CmpEpu16Mask128 | O::CmpEpu16Mask256 => "vpcmpuw",
                O::CmpEpi16Mask512 | O::CmpEpi16Mask128 | O::CmpEpi16Mask256 => "vpcmpw",
                O::CmpeqEpu32Mask512 | O::CmpEpu32Mask128 | O::CmpEpu32Mask256 => "vpcmpud",
                O::CmpEpi32Mask512 | O::CmpEpi32Mask128 | O::CmpEpi32Mask256 => "vpcmpd",
                O::CmpeqEpu64Mask512 | O::CmpEpu64Mask128 | O::CmpEpu64Mask256 => "vpcmpuq",
                O::CmpEpi64Mask512 | O::CmpEpi64Mask128 | O::CmpEpi64Mask256 => "vpcmpq",
                _ => unreachable!(),
            };
            let (kmov, dst) = X86Codegen::mask_compare_kmov(inst, bytes);
            let elem_bits: usize = match inst {
                "vpcmpub" | "vpcmpb" => 8,
                "vpcmpuw" | "vpcmpw" => 16,
                "vpcmpud" | "vpcmpd" => 32,
                _ => 64,
            };
            let lanes = bytes * 8 / elem_bits;
            let bits = match kmov {
                "kmovw" => 16,
                "kmovd" => 32,
                "kmovq" => 64,
                _ => panic!("unknown kmov {kmov}"),
            };
            assert!(bits >= lanes, "{op:?}: KL={lanes} does not fit in {kmov}");
            // Minimality: stepping DOWN one size must under-cover KL.
            assert!(
                bits == 16 || (bits >> 1) < lanes,
                "{op:?}: {kmov} is not the narrowest covering move"
            );
            assert_eq!(dst, if kmov == "kmovq" { "rax" } else { "eax" });
        }
    }

    /// Fail-closed unknowns and the exact 512-bit/8-bit `kmovq` boundary.
    #[test]
    fn unknown_or_widest_shapes_keep_the_64_bit_move() {
        assert_eq!(
            X86Codegen::mask_compare_kmov("vpcmpb", 64),
            ("kmovq", "rax")
        );
        assert_eq!(
            X86Codegen::mask_compare_kmov("vpcmpeqb", 64),
            ("kmovq", "rax")
        );
        assert_eq!(
            X86Codegen::mask_compare_kmov("vpcmpw", 64),
            ("kmovd", "eax")
        );
        assert_eq!(
            X86Codegen::mask_compare_kmov("vpcmpd", 64),
            ("kmovw", "eax")
        );
        assert_eq!(
            X86Codegen::mask_compare_kmov("vpcmpq", 32),
            ("kmovw", "eax")
        );
        assert_eq!(
            X86Codegen::mask_compare_kmov("vpcmpb", 32),
            ("kmovd", "eax")
        );
        assert_eq!(
            X86Codegen::mask_compare_kmov("vpcmpb", 16),
            ("kmovw", "eax")
        );
    }
}

/// SA-05 / SA-33: operand-role and upper-state contracts for the generic-SIMD
/// (512-bit EVEX) dispatcher.
///
/// Both defects were *table drift*, not algorithm bugs: the 512-bit arm
/// disagreed with its 128/256-bit twins about commutativity, and the
/// `vzeroupper` obligation was inferred from a `format!("{:?}")` substring
/// instead of the register actually written.  The tests below pin the emitted
/// assembly, so a future re-broadening of either rule fails here rather than
/// in a user's `vpmaddubsw` result or in an AVX->SSE transition penalty.
#[cfg(test)]
mod simd_operand_role_and_upper_state_tests {
    use super::test_fixtures::slot_vector;
    use super::*;
    use crate::backend::state::StackSlot;
    use crate::ir::reexports::IrConst;

    /// Values 0/1 are 512-bit vector values with real frame slots; `folded`
    /// selects which one is memory-foldable.  The other is claimed in a ZMM
    /// live register, which is exactly what makes `evex_arg_mem` refuse to
    /// fold it (its slot may be stale).  This drives the real fold decision,
    /// not a mocked predicate.
    fn codegen_with_one_foldable_arg(folded: u32) -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.state.vector_values.extend([0, 1, 2]);
        // The dispatcher skips a destination with zero uses as dead code, so
        // the fixture must give the result a real use or every assertion below
        // would be vacuous (empty output, nothing emitted).
        cg.state.value_use_counts = vec![1; 3];
        cg.state.value_locations.insert(0, StackSlot(-64));
        cg.state.value_locations.insert(1, StackSlot(-128));
        cg.state.value_locations.insert(2, StackSlot(-192));
        let reg_only = if folded == 0 { 1 } else { 0 };
        cg.state.vec_claim_live_reg(reg_only, "zmm5");
        cg
    }

    /// `vpmaddubsw` reads vvvv as UNSIGNED bytes and r/m as SIGNED bytes, so
    /// IR args[0] must reach the register and only args[1] may be folded.
    ///
    /// With `commutative = true` the `(Some(m0), _)` arm fired for a foldable
    /// args[0] -- the ubiquitous
    /// `_mm512_maddubs_epi16(_mm512_loadu_si512(p), w)` shape -- and emitted
    /// `vpmaddubsw <a>, %zmm1, %zmm0`, feeding the unsigned stream to the
    /// signed multiplier.  Every lane product with a high bit set was wrong.
    #[test]
    fn maddubs512_never_folds_the_unsigned_stream_into_the_signed_slot() {
        for folded in [0u32, 1u32] {
            let mut cg = codegen_with_one_foldable_arg(folded);
            let mem0 = cg.slot_ref(-64);
            let mem1 = cg.slot_ref(-128);
            assert!(
                cg.emit_simd_op(
                    &None,
                    &IntrinsicOp::Pmaddubsw512,
                    &Some(Value(2)),
                    &[Operand::Value(Value(0)), Operand::Value(Value(1))],
                ),
                "Pmaddubsw512 must be handled by the SIMD dispatcher"
            );
            let out = cg.state.out.buf.clone();
            assert!(out.contains("vpmaddubsw"), "op not emitted: {out}");
            if folded == 0 {
                // args[0] (unsigned) MUST be materialized into the register.
                assert!(
                    !out.contains(&format!("vpmaddubsw {mem0},")),
                    "unsigned stream was folded into the SIGNED r/m slot: {out}"
                );
                assert!(
                    out.contains(&format!("vmovdqu64 {mem0}, %zmm0")),
                    "args[0] must be loaded into the vvvv register: {out}"
                );
            } else {
                // Folding the RIGHT (signed) operand is legal and must survive
                // -- the fix may not cost an instruction in the safe direction.
                assert!(
                    out.contains(&format!("vpmaddubsw {mem1}, %zmm0, %zmm0")),
                    "safe right-operand memory fold was lost: {out}"
                );
            }
        }
    }

    /// The commutative twin must KEEP folding both sides: `vpmaddwd` has two
    /// signed word sources, so the roles are symmetric.  Without this control
    /// a blanket `commutative = false` would pass the test above while
    /// pessimizing every genuinely commutative 512-bit op.
    #[test]
    fn maddwd512_still_folds_the_left_operand_because_it_is_symmetric() {
        let mut cg = codegen_with_one_foldable_arg(0);
        let mem0 = cg.slot_ref(-64);
        assert!(cg.emit_simd_op(
            &None,
            &IntrinsicOp::Pmaddwd512,
            &Some(Value(2)),
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        ));
        let out = &cg.state.out.buf;
        assert!(
            out.contains(&format!("vpmaddwd {mem0}, %zmm1, %zmm0")),
            "a symmetric op must keep its left memory fold: {out}"
        );
    }

    /// The wide EVEX ops without a width digit in their name write ymm/zmm,
    /// and the text says so, which is what the `vzeroupper` placement reads
    /// (`x86_vzeroupper`).  A rule by opcode name
    /// (`format!("{:?}").contains("256" | "512")`) missed every one of these.
    #[test]
    fn digitless_wide_evex_ops_write_a_wide_register() {
        let cases: &[(IntrinsicOp, &[Operand])] = &[
            (
                IntrinsicOp::InsertI32x8,
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Const(IrConst::I64(1)),
                ],
            ),
            (
                IntrinsicOp::InsertI64x4,
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Const(IrConst::I64(1)),
                ],
            ),
            (
                IntrinsicOp::PermutexvarEp32,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))],
            ),
            (
                IntrinsicOp::PermutexvarEp64,
                &[Operand::Value(Value(0)), Operand::Value(Value(1))],
            ),
            (
                IntrinsicOp::ExtractI32x8,
                &[Operand::Value(Value(0)), Operand::Const(IrConst::I64(1))],
            ),
            (
                IntrinsicOp::ExtractI64x4,
                &[Operand::Value(Value(0)), Operand::Const(IrConst::I64(1))],
            ),
        ];
        for (op, args) in cases {
            let mut cg = codegen_with_one_foldable_arg(1);
            assert!(
                cg.emit_simd_op(&None, op, &Some(Value(2)), args),
                "{op:?} must be handled by the SIMD dispatcher"
            );
            assert!(
                crate::backend::x86_vzeroupper::writes_wide_register(&cg.state.out.buf),
                "{op:?} writes no wide register: {}",
                cg.state.out.buf
            );
        }
    }

    /// `vec_live_regs` is WIDTH-POLYGLOT: one map, three spellings (`%xmmN`
    /// from a 128-bit producer, `%ymmN` from 256, `%zmmN` from EVEX). The EVEX
    /// loader writes `%zmm{target}`, so it may only consume a `%zmm` claim. A
    /// raw read here spliced `%xmm3`/`%ymm3` into a `zmm0` operand:
    /// `vmovdqa64 %xmm3, %zmm0` mixes widths, which is an illegal encoding the
    /// assembler rejects outright -- a valid program failed to build.
    ///
    /// The `%zmm` case is the control: the filtered path must still take the
    /// register and still move it aside, or the de-facto fix would be "never
    /// reuse a claim here" and every EVEX operand would pay a reload.
    #[test]
    fn evex_load_arg_to_ignores_claims_of_the_wrong_width() {
        for wrong in ["xmm3", "ymm3"] {
            let mut cg = X86Codegen::new();
            slot_vector(&mut cg, 7);
            cg.state.vec_live_regs.insert(7, wrong);
            cg.evex_load_arg_to(&Operand::Value(Value(7)), "zmm0");
            let out = cg.state.out.buf.clone();
            assert!(
                !out.contains("vmovdqa64"),
                "a {wrong} claim must not be moved into a zmm operand: the \
                 widths would not match: {out}"
            );
            assert!(
                out.contains("vmovdqu64 -32(%rbp), %zmm0"),
                "the width-matched slot load must run instead: {out}"
            );
        }
        // Control: a `%zmm` claim takes the register path, with no reload.
        let mut cg = X86Codegen::new();
        slot_vector(&mut cg, 7);
        cg.state.vec_live_regs.insert(7, "zmm3");
        cg.evex_load_arg_to(&Operand::Value(Value(7)), "zmm0");
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains("vmovdqa64 %zmm3, %zmm0"),
            "a width-matched claim must still be reused: {out}"
        );
        assert!(
            !out.contains("vmovdqu64"),
            "and must not be reloaded: {out}"
        );
    }

    /// The VEX.256 broadcast reads a `%ymm` source operand. `vec_live_regs`
    /// also carries `%xmm` (128-bit producers) and `%zmm` (EVEX producers)
    /// claims, neither legal in a VEX.256 source: `vbroadcastss %xmm3, %ymm0`
    /// mixes widths and `%zmm3` is not encodable in a VEX instruction at all.
    /// The loader read the raw map, so a value homed at 128 bits by an earlier
    /// `VecAddF32x4` turned a valid broadcast into an assembler error.
    ///
    /// The control pins the other direction: a `%ymm` claim must still be
    /// consumed, or the de-facto fix would be "never use the claim here" and
    /// every broadcast after a 256-bit producer would reload.
    #[test]
    fn avx_broadcast_ignores_claims_of_the_wrong_width() {
        // Both permissions: AVX2 has the register-source broadcast; plain AVX
        // must reach the same value through its AVX1 spelling.
        for (wrong, avx2) in [
            ("xmm3", true),
            ("zmm3", true),
            ("xmm3", false),
            ("zmm3", false),
        ] {
            let mut cg = X86Codegen::new();
            cg.avx2_enabled = avx2;
            slot_vector(&mut cg, 0);
            // The result needs a home of its own: `avx_store_dest` resolves the
            // destination's slot or register, and asserts (debug builds) when
            // it has neither. Value 9 is the destination in this fixture.
            slot_vector(&mut cg, 9);
            cg.state.vec_live_regs.insert(0, wrong);
            let handled = cg.emit_simd_op(
                &Some(Value(9)),
                &IntrinsicOp::Vbroadcastss,
                &Some(Value(9)),
                &[Operand::Value(Value(0))],
            );
            let out = cg.state.out.buf.clone();
            assert!(handled, "the Vbroadcastss arm must handle the op");
            assert!(
                !out.contains(&format!("vbroadcastss %{wrong}, %ymm0")),
                "a {wrong} claim must not feed a VEX.256 source operand: {out}"
            );
            // Either legitimate fallback is acceptable, and the emitter picks
            // the better one: the MEMORY FOLD (`vbroadcastss -32(%rbp), %ymm0`,
            // one instruction, no staging) when the value is slot-homed, or the
            // staging load (`%xmm1`) when it is not. Pinning only the wrong
            // register is the invariant; pinning which fallback runs would
            // forbid an improvement.
            // Under AVX1 the staged register form does not exist: the AVX1
            // splat is `vshufps` on the staged %xmm1 plus a `vinsertf128`.
            assert!(
                out.contains("vbroadcastss -32(%rbp), %ymm0")
                    || out.contains("vbroadcastss %xmm1, %ymm0")
                    || (!avx2 && out.contains("vshufps $0, %xmm1, %xmm1, %xmm0")),
                "a wrong-width claim must fall back to the slot (fold or \
                 staging load): {out}"
            );
        }
        // Control: an `%ymm` claim is exactly the right width and is used.
        let mut cg = X86Codegen::new();
        slot_vector(&mut cg, 0);
        slot_vector(&mut cg, 9);
        cg.state.vec_live_regs.insert(0, "ymm3");
        let handled = cg.emit_simd_op(
            &Some(Value(9)),
            &IntrinsicOp::Vbroadcastss,
            &Some(Value(9)),
            &[Operand::Value(Value(0))],
        );
        let out = cg.state.out.buf.clone();
        assert!(handled, "the Vbroadcastss arm must handle the op");
        // The claim is VALID here, so the arm may use it -- and it does when
        // that is the cheapest form. What must not happen is a REGISTER COPY:
        // with the fold available (`vbroadcastss mem, %ymm0`) moving `%ymm3`
        // into `%ymm0` first would be a wasted instruction. Assert the
        // instruction count, not which of the two optimal spellings wins, so a
        // better emitter is never regressed into a test failure.
        // Plain AVX (this control's default) spells the same use as the AVX1
        // staging: `vshufps` reads the claim's low lane, no `%ymm` copy.
        assert!(
            out.contains("vbroadcastss %ymm3, %ymm0")
                || out.contains("vbroadcastss -32(%rbp), %ymm0")
                || out.contains("vshufps $0, %xmm3, %xmm3, %xmm0"),
            "a width-matched claim must reach the broadcast without a register \
             copy: {out}"
        );
        assert!(
            !out.contains("vmovdqa"),
            "no staging copy may be emitted when the value has a home: {out}"
        );
    }
}

/// SA-11: the three FMA3 digit permutations are three DIFFERENT expressions,
/// and the emitter must realise `a·b + c` for every one of them.
///
/// Intel SDM maps the digit triple onto the three operand roles:
///
/// ```text
/// 132:  dst = dst  * src3 + src2
/// 213:  dst = src2 * dst  + src3
/// 231:  dst = src2 * src3 + dst     <- the destination is the ADDEND
/// ```
///
/// Read uniformly as `args = [a, b, c]`, the 231 spelling therefore needs the
/// destination register to hold `c`, not `a`.  Before this fix all six
/// spellings emitted one placement, so `vfmadd231ps` computed `b·c + a` —
/// silently, and reachable only through a raw `__lccc_simd*` builtin call, so
/// no header-level test could see it.
///
/// The assertion is on the operand ROLE, not a fixed string: a later emitter
/// may choose different scratch registers as long as the roles stay right.
/// Every spelling is resolved through `lccc_simd_lookup`, the single table the
/// front end uses, so a rename fails here rather than in production.
/// SA-11: the three FMA3 digit permutations are three DIFFERENT expressions.
///
/// Measured on this host with a=3, b=5, c=7 and the placement the emitter used
/// for every spelling before SA-11 (`rm=b, vvvv=c, dst=a`):
///
/// ```text
/// 132 -> 22.0  == a*b + c   correct
/// 213 -> 26.0  == c*a + b   WRONG
/// 231 -> 38.0  == b*c + a   WRONG
/// ```
///
/// Only 132 was ever right, and 213 is not fixable by swapping its two
/// multiplicand slots (both are multiplicands there) -- the ADDEND role has to
/// move.  So each spelling gets its own assignment, and this test pins the
/// assignment for all six spellings at both widths by reading the roles back
/// out of the emitted instruction.
///
/// `132` is additionally pinned to be BYTE-IDENTICAL to the pre-fix stream,
/// because that is the placement every public `_mm[_256]_fmadd_*` macro uses
/// and a fix for a raw-builtin-only defect must not perturb the hot path.
#[cfg(test)]
mod fma_role_order_tests {
    use super::test_fixtures::slot_vector;
    use super::*;
    use crate::ir::lowering::{LcccSimdClass, lccc_simd_lookup};

    /// Home `id` at a DISTINCT 32-byte slot.  `slot_vector` gives every id the
    /// same `-32` slot, which is fine for single-value fixtures but would let
    /// an operand-role swap hide behind a shared address here.
    fn distinct_slot_vector(cg: &mut X86Codegen, id: u32) {
        slot_vector(cg, id);
        cg.state.value_locations.insert(
            id,
            crate::backend::state::StackSlot(-32 * (i64::from(id) + 1)),
        );
    }

    /// The `(%rbp)` home `distinct_slot_vector` produces for operand `id`.
    fn home(id: u32) -> String {
        format!("-{}(%rbp)", 32 * (id + 1))
    }

    /// The table key for one FMA spelling, resolved the way the front end
    /// resolves it.
    ///
    /// The `v` prefix is NOT uniform across widths: GCC spells the 128-bit
    /// rows `fmadd132ps128` but the wider ones `vfmadd132ps256` /
    /// `vfmadd132ps512`, and the table mirrors the header keys exactly.
    /// `lower_lccc_simd` copes by trying `name` and then `name + width`;
    /// hard-coding either spelling in a test is what would break -- the first
    /// draft of this module built `fmadd...256` unconditionally and panicked
    /// at 256.
    ///
    /// Asserts EXACTLY ONE key matches.  Two keys for one spelling would mean
    /// the lookup accepts either spelling for the same instruction, which no
    /// caller can rely on, so it is a table defect rather than a test
    /// preference.
    fn resolve_fma(
        width: &str,
        float: &str,
        digits: &str,
    ) -> (String, LcccSimdClass, IntrinsicOp, usize) {
        let mut hits = Vec::new();
        for key in [
            format!("fmadd{digits}{float}{width}"),
            format!("vfmadd{digits}{float}{width}"),
        ] {
            if let Some((class, op, _, nargs)) = lccc_simd_lookup(&key) {
                hits.push((key, class, op, nargs));
            }
        }
        assert_eq!(
            hits.len(),
            1,
            "width {width} {float} {digits}: expected exactly one table spelling, got {hits:?}"
        );
        hits.pop().expect("exactly one hit asserted above")
    }

    /// `(mnemonic, op)` for every 128/256-bit spelling, resolved through the
    /// front end's own table so a rename fails here, not in production.
    ///
    /// The class is ASSERTED, not just carried: `x86_codegen` decides between
    /// the 128- and 256-bit emitter arm from the operand width, so a row that
    /// said `fmadd...256` but declared `Vec128` would put a 256-bit value
    /// through the xmm path.  Nothing downstream re-checks that pairing, which
    /// makes the table the single point where it can be caught.
    fn spellings(width: &str) -> Vec<(String, IntrinsicOp)> {
        let want_class = match width {
            "128" => LcccSimdClass::Vec128,
            "256" => LcccSimdClass::Vec256,
            other => panic!("no FMA3 spelling has width {other}"),
        };
        let mut v = Vec::new();
        for float in ["ps", "pd"] {
            for digits in ["132", "213", "231"] {
                let (key, class, op, nargs) = resolve_fma(width, float, digits);
                assert_eq!(nargs, 3, "`{key}` takes three operands");
                assert_eq!(
                    class, want_class,
                    "`{key}` must be classed as the {width}-bit row"
                );
                v.push((format!("vfmadd{digits}{float}{width}"), op));
            }
        }
        v
    }

    /// The single `vfmadd*` instruction in `out` as `(mnemonic, rm, vvvv,
    /// dst)` from AT&T `mnemonic %rm, %vvvv, %dst`.
    fn parse_fma(out: &str) -> Option<(String, String, String, String)> {
        out.lines().find_map(|line| {
            let t = line.trim();
            if !t.starts_with("vfmadd") {
                return None;
            }
            let mut it = t.split_whitespace();
            let mnemonic = it.next()?.to_string();
            let rm = it.next()?.trim_end_matches(',').to_string();
            let vvvv = it.next()?.trim_end_matches(',').to_string();
            let dst = it.next()?.to_string();
            Some((mnemonic, rm, vvvv, dst))
        })
    }

    /// Which operand (`0` = a, `1` = b, `2` = c) a register name holds, given
    /// that the fixture homes a/b/c at `home(0..3)` and staging puts them in
    /// `xmm0..2` / `ymm0..2`.  Returns `None` for anything unrecognised so a
    /// new scratch register fails loudly instead of being waved through.
    fn which_operand(reg: &str) -> Option<u32> {
        let bare = reg.trim_start_matches('%');
        for id in 0..3u32 {
            if bare == home(id) {
                return Some(id);
            }
            for prefix in ["xmm", "ymm", "zmm"] {
                if bare == format!("{prefix}{id}") {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Every spelling must compute `a*b + c`, i.e. place `c` in the
    /// destination for 231, `a` and `b` as multiplicands for 213, and `a` in
    /// the destination for 132.
    #[test]
    fn every_fma_spelling_places_the_addend_where_its_digits_require() {
        for (width, is_256) in [("128", false), ("256", true)] {
            for (name, op) in spellings(width) {
                let mut cg = X86Codegen::new();
                for id in 0..3u32 {
                    distinct_slot_vector(&mut cg, id);
                }
                distinct_slot_vector(&mut cg, 9);
                let args = [
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Value(Value(2)),
                ];
                if is_256 {
                    cg.emit_avx_fp_256_op(&Value(9), &op, &args);
                } else {
                    cg.emit_sse_fp_128_op(&Value(9), &op, &args);
                }
                let out = cg.state.out.buf.clone();
                let (got, rm, vvvv, dst) =
                    parse_fma(&out).unwrap_or_else(|| panic!("{name}: no vfmadd* in {out:?}"));
                assert_eq!(
                    fma_role_order(&got),
                    fma_role_order(&name),
                    "{name}: emitted a different permutation ({got}): {out}"
                );
                // The three roles must be three DISTINCT operands, or the
                // expression is not `a*b + c` at all.
                let roles = [
                    which_operand(&rm).unwrap_or_else(|| panic!("{name}: rm {rm} in {out}")),
                    which_operand(&vvvv).unwrap_or_else(|| panic!("{name}: vvvv {vvvv} in {out}")),
                    which_operand(&dst).unwrap_or_else(|| panic!("{name}: dst {dst} in {out}")),
                ];
                let mut sorted = roles;
                sorted.sort_unstable();
                assert_eq!(
                    sorted,
                    [0, 1, 2],
                    "{name}: roles must be a permutation of a/b/c, got {roles:?}: {out}"
                );
                // The digit order fixes exactly which role `c` (the addend for
                // 231) and `a` take.
                match fma_role_order(&name) {
                    // 132: dst = dst*rm + vvvv, destination must be `a`.
                    FmaRoleOrder::RmBVvvvCDstA => assert_eq!(
                        (roles[2], roles[0], roles[1]),
                        (0, 1, 2),
                        "{name}: 132 needs dst=a, rm=b, vvvv=c: {out}"
                    ),
                    // 213: dst = vvvv*dst + rm, so the ADDEND (`c`) is the rm
                    // slot and the destination is a multiplicand.
                    FmaRoleOrder::RmCVvvvADstB => assert_eq!(
                        (roles[0], roles[1], roles[2]),
                        (2, 0, 1),
                        "{name}: 213 needs rm=c (the addend), vvvv=a, dst=b: {out}"
                    ),
                    // 231: dst = vvvv*rm + dst, so the ADDEND (`c`) is the dst.
                    FmaRoleOrder::RmBVvvvADstC => assert_eq!(
                        (roles[0], roles[1], roles[2]),
                        (1, 0, 2),
                        "{name}: 231 needs rm=b, vvvv=a, dst=c (the addend): {out}"
                    ),
                }
            }
        }
    }

    /// The 132 placement — the only one any public macro emits — must not move.
    #[test]
    fn fma132_placement_is_unchanged() {
        for (width, is_256) in [("128", false), ("256", true)] {
            for float in ["ps", "pd"] {
                let (_, _, op, _) = resolve_fma(width, float, "132");
                let mut cg = X86Codegen::new();
                for id in 0..3u32 {
                    distinct_slot_vector(&mut cg, id);
                }
                distinct_slot_vector(&mut cg, 9);
                let args = [
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Value(Value(2)),
                ];
                if is_256 {
                    cg.emit_avx_fp_256_op(&Value(9), &op, &args);
                } else {
                    cg.emit_sse_fp_128_op(&Value(9), &op, &args);
                }
                let out = cg.state.out.buf.clone();
                let (_, _, _, dst) = parse_fma(&out).expect("a vfmadd* instruction");
                assert_eq!(
                    which_operand(&dst),
                    Some(0),
                    "width {width} {float}: the 132 destination must stay a's \
                     home: {out}"
                );
            }
        }
    }

    /// The decoded role order for every mnemonic the emitter can be handed,
    /// including every table spelling and the unrecognised-name fallback.
    ///
    /// The width-suffixed rows are the regression: the parser used to take
    /// EVERY digit in the string, so `vfmadd213ps128` became `"213128"`, missed
    /// and fell through to the 132 placement -- 213 silently mis-computing as
    /// 132, which is the SA-11 defect over again.  Both suffix conventions are
    /// covered because the table uses them both: 128-bit keys carry no `v` and
    /// no width marker beyond `...128`, while 256/512 keep the `v`.
    #[test]
    fn fma_role_order_decodes_every_spelling_and_defaults_to_132() {
        for (inst, want) in [
            // Bare operation field (what the three emit sites pass).
            ("vfmadd132ps", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmadd213pd", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231ps", FmaRoleOrder::RmBVvvvADstC),
            // 128-bit table keys: no `v`, width marker after the lane type.
            ("fmadd132ps128", FmaRoleOrder::RmBVvvvCDstA),
            ("fmadd213ps128", FmaRoleOrder::RmCVvvvADstB),
            ("fmadd231pd128", FmaRoleOrder::RmBVvvvADstC),
            // 256/512-bit table keys: `v` prefix, width marker after the lane.
            ("vfmadd132ps256", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmadd213ps256", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231pd256", FmaRoleOrder::RmBVvvvADstC),
            ("vfmadd132ps512", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmadd213pd512", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231ps512", FmaRoleOrder::RmBVvvvADstC),
            // The two shapes the emitter used to see in the 256-bit path.
            ("vfmadd132psv256", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmadd213pdv256", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231psv512", FmaRoleOrder::RmBVvvvADstC),
            // Unknown digits must not silently become 231 or 213, and a
            // digit-less name must not either.
            ("vfmadd999ps", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmaddps", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmaddsoftps", FmaRoleOrder::RmBVvvvCDstA),
        ] {
            assert_eq!(fma_role_order(inst), want, "{inst}");
        }
    }
}

/// The VEX lane-mask select (`vblendvps`/`vblendvpd`) is plain **AVX**, so a
/// `-mavx -mno-avx2` target must emit it.
///
/// The dispatch gated it on `sse41 && avx2_enabled` — one ISA level too
/// strict.  `vblendvps` is VEX.128.66.0F3A.W0 4A and `vblendvpd` is
/// `...W0 4B`; both round-trip through `as`/`objdump` at `-mavx` with no AVX2
/// feature involved.  Gating on `isa.avx` makes that target two or three
/// instructions lighter per blend (`vblendvps` instead of
/// `psrad`/`pshufd` + `andps`/`andnps`/`orps`), which is the whole point of
/// this arm existing.
///
/// The test is on the EMITTED MNEMONIC, not on the branch, so any future
/// refactor that keeps the fast path keeps the test green.
#[cfg(test)]
mod blendv_vex_gate_tests {
    use super::test_fixtures::slot_vector;
    use super::*;
    use crate::backend::x86::isa::X86Isa;

    fn codegen_with(avx: bool) -> X86Codegen {
        let mut cg = X86Codegen::new();
        // SSE2 baseline + exactly the feature under test; no SSE4.1 and no
        // AVX2, so anything the arm emits is attributable to `avx` alone.
        cg.isa = X86Isa {
            simd: true,
            sse41: false,
            avx,
            ymm: false,
            fma: false,
            movbe: false,
            cx16: false,
        };
        cg.avx2_enabled = false;
        cg
    }

    #[test]
    fn avx_without_avx2_emits_the_one_instruction_lane_select() {
        let mut cg = codegen_with(true);
        slot_vector(&mut cg, 0);
        slot_vector(&mut cg, 1);
        slot_vector(&mut cg, 2);
        slot_vector(&mut cg, 9);
        cg.emit_sse_blendv_128(
            &Value(9),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(2)),
            ],
            super::super::intrinsics::BlendvDomain::Ps,
        );
        let out = cg.state.out.buf.clone();
        assert!(
            out.contains("vblendvps"),
            "-mavx must emit the one-instruction VEX select: {out}"
        );
        // ... and neither the bitwise triple nor the SA-10 canonicalization.
        for slow in ["andps", "andnps", "orps", "psrad", "pshufd"] {
            assert!(
                !out.contains(slow),
                "-mavx must not pay the SSEx path's `{slow}`: {out}"
            );
        }
    }

    #[test]
    fn sse41_without_avx_keeps_the_canonicalised_bitwise_select() {
        let mut cg = codegen_with(false);
        cg.isa.sse41 = true; // SSE4.1 but -mno-avx: no VEX encoding is legal
        slot_vector(&mut cg, 0);
        slot_vector(&mut cg, 1);
        slot_vector(&mut cg, 2);
        slot_vector(&mut cg, 9);
        cg.emit_sse_blendv_128(
            &Value(9),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(2)),
            ],
            super::super::intrinsics::BlendvDomain::Ps,
        );
        let out = cg.state.out.buf.clone();
        assert!(
            !out.contains("vblendvps"),
            "a VEX encoding without -mavx is a SIGILL: {out}"
        );
        // SA-10 canonicalization must still be present, or every
        // non-compare-produced mask silently changes meaning.
        assert!(
            out.contains("psrad $31"),
            "the SSE path must broadcast the dword sign (SA-10): {out}"
        );
        assert!(out.contains("andps") && out.contains("orps"), "{out}");
    }
}

/// The emitters against `backend::x86_zmm_homes::signature`: every row is
/// run through its emitter with its operands in registers, in memory and
/// in both, and with the result sharing the register of each source in
/// turn. The text is executed symbolically, and what the destination ends
/// up holding must be what the all-in-memory path of the same operation
/// computes: the path every 512-bit test of the corpus went through before
/// there were homes.
#[cfg(test)]
mod zmm_home_tests {
    use super::*;
    use crate::backend::state::StackSlot;
    use crate::backend::x86_zmm_homes::{signature, signature_ops};
    use std::collections::BTreeMap;

    /// The value of a pointer argument that is not a vector: a count.
    const COUNT: u32 = 4;
    /// Auxiliary non-512-bit operands (mask, narrow vector, raw pointer).
    const AUX0: u32 = 5;
    const AUX1: u32 = 6;
    /// The destination.
    const DEST: u32 = 3;

    /// Where an operand is.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Place {
        Home(u8),
        /// Its own 64 bytes of stack.
        Memory,
    }

    fn slot_of(value: u32) -> i64 {
        -64 * (i64::from(value) + 1)
    }

    fn codegen(places: &[Place], dest: Option<Place>) -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.state.value_use_counts = vec![1; 10];
        let put = |cg: &mut X86Codegen, value: u32, place: Place| match place {
            Place::Home(register) => {
                cg.zmm_homes.insert(value, register);
            }
            Place::Memory => {
                cg.state
                    .value_locations
                    .insert(value, StackSlot(slot_of(value)));
                cg.state.vector_values.insert(value);
            }
        };
        for (value, place) in places.iter().enumerate() {
            put(&mut cg, value as u32, *place);
        }
        if let Some(place) = dest {
            put(&mut cg, DEST, place);
        }
        // Non-512-bit helper operands in their own stack slots.
        cg.state.value_locations.insert(COUNT, StackSlot(-8));
        cg.state
            .value_locations
            .insert(AUX0, StackSlot(slot_of(AUX0)));
        cg.state
            .value_locations
            .insert(AUX1, StackSlot(slot_of(AUX1)));
        cg
    }

    /// The registers and the memory of a symbolic run: each holds the
    /// expression that computed it.
    #[derive(Default)]
    struct Machine {
        registers: BTreeMap<String, String>,
        memory: Vec<(String, String)>,
    }

    fn operands(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0;
        let mut current = String::new();
        for c in text.chars() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(current.trim().to_string());
                    current.clear();
                    continue;
                }
                _ => {}
            }
            current.push(c);
        }
        if !current.trim().is_empty() {
            out.push(current.trim().to_string());
        }
        out
    }

    /// One name for every spelling of a register: `v16` for `%xmm16`,
    /// `%ymm16` and `%zmm16`, `rax` for `%eax`.
    fn register(operand: &str) -> Option<String> {
        let name = operand.strip_prefix('%')?;
        if name.contains('(') {
            return None;
        }
        for prefix in ["xmm", "ymm", "zmm"] {
            if let Some(number) = name.strip_prefix(prefix) {
                return Some(format!("v{number}"));
            }
        }
        Some(
            match name {
                "eax" | "ax" | "al" => "rax",
                other => other,
            }
            .to_string(),
        )
    }

    impl Machine {
        /// The memory an operand names: `(%rax)` is the place whose
        /// address `leaq` put in `%rax`.
        fn place(&self, operand: &str) -> String {
            operand
                .strip_prefix("(%")
                .and_then(|rest| rest.strip_suffix(')'))
                .filter(|name| !name.contains(','))
                .and_then(|name| self.registers.get(name))
                .and_then(|value| value.strip_prefix('&'))
                .map_or_else(|| operand.to_string(), str::to_string)
        }

        fn read(&self, operand: &str) -> String {
            match register(operand) {
                Some(name) => self
                    .registers
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| format!("in({name})")),
                None if operand.starts_with('$') => operand.to_string(),
                None => {
                    let place = self.place(operand);
                    self.memory
                        .iter()
                        .rev()
                        .find(|(written, _)| *written == place)
                        .map(|(_, value)| value.clone())
                        .unwrap_or_else(|| format!("[{place}]"))
                }
            }
        }

        fn run(text: &str) -> Machine {
            let mut machine = Machine::default();
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('.') {
                    continue;
                }
                let (mnemonic, rest) = line.split_once(' ').unwrap_or((line, ""));
                let mut operands = operands(rest);
                let Some(raw_target) = operands.pop() else {
                    continue;
                };
                // Split optional EVEX masking suffix (`{%k1}{z}` or `{%k1}`).
                let (target, mask_suffix) = match raw_target.find('{') {
                    Some(pos) => (&raw_target[..pos], &raw_target[pos..]),
                    None => (raw_target.as_str(), ""),
                };
                let mut sources: Vec<String> = operands
                    .iter()
                    .map(|operand| machine.read(operand))
                    .collect();
                let is_move = mask_suffix.is_empty()
                    && matches!(mnemonic, "vmovdqa64" | "vmovdqu64" | "vmovdqu")
                    && sources.len() == 1;
                let is_low256_cast = mask_suffix.is_empty()
                    && mnemonic == "vextracti64x4"
                    && sources.len() == 2
                    && sources[0] == "$0";
                let is_merge_mask = !mask_suffix.is_empty() && !mask_suffix.contains("{z}");
                let tied = is_merge_mask
                    || [
                        "vpternlog",
                        "vfmadd",
                        "vfmsub",
                        "vfnmadd",
                        "vfnmsub",
                        "vpdpbusd",
                    ]
                    .iter()
                    .any(|prefix| mnemonic.starts_with(prefix));
                if tied && register(target).is_some() {
                    sources.push(machine.read(target));
                }
                let value = if is_move {
                    sources.remove(0)
                } else if is_low256_cast {
                    sources.remove(1)
                } else if mnemonic == "leaq" {
                    format!("&{}", machine.place(&operands[0]))
                } else if !mask_suffix.is_empty() {
                    format!(
                        "{mnemonic}{mask_suffix}({}, {})",
                        sources.join(", "),
                        machine.read("%k1")
                    )
                } else {
                    format!("{mnemonic}({})", sources.join(", "))
                };
                match register(target) {
                    Some(name) => {
                        machine.registers.insert(name, value);
                    }
                    None => {
                        let place = machine.place(target);
                        machine.memory.push((place, value));
                    }
                }
            }
            machine
        }

        fn holds(&self, name: &str) -> String {
            self.read(&format!("%{name}"))
        }
    }

    fn writes_narrow_or_raw_dest(op: IntrinsicOp) -> bool {
        use IntrinsicOp::*;
        matches!(
            op,
            ExtractI32x4
                | ExtractI64x2
                | ExtractI32x8
                | ExtractI64x4
                | Cast512to256
                | CvtPd2Ps512
                | CvtPd2Ep32_512
                | CvttPd2Ep32_512
                | MaskStoreuEpi8_512
                | MaskzExtractI32x4
                | MaskzExtractI64x4
                | MaskzExtractI64x2
        )
    }

    fn has_non_512_operands(op: IntrinsicOp) -> bool {
        use IntrinsicOp::*;
        matches!(
            op,
            Pmovzxbw512
                | Pmovzxbd512
                | Pmovzxbq512
                | Pmovzxwd512
                | Pmovzxwq512
                | Pmovzxdq512
                | Pmovsxbw512
                | Pmovsxbd512
                | Pmovsxbq512
                | Pmovsxwd512
                | Pmovsxwq512
                | Pmovsxdq512
                | CvtPs2Pd512
                | CvtEp32_2Pd512
                | CvtPd2Ps512
                | CvtPd2Ep32_512
                | CvttPd2Ep32_512
                | BroadcastI32x4
                | BroadcastI64x2
                | BroadcastI32x8
                | BroadcastI64x4
                | Zext128to512
                | Cast128to512
                | Cast256to512
                | Cast512to256
                | InsertI32x4
                | InsertI64x2
                | InsertI32x8
                | InsertI64x4
                | ExtractI32x4
                | ExtractI64x2
                | ExtractI32x8
                | ExtractI64x4
                | ReduceAddEpu32_512
                | ReduceAddEpu64_512
                | MaskzLoaduEpi8_512
                | MaskLoaduEpi8_512
                | MaskStoreuEpi8_512
                | MaskzMaddubsEpi16_512
                | MaskzSet1Epi16_512
                | MaskzSet1Epi32_512
                | MaskzSet1Epi64x512
                | MaskzInsertI64x2
                | MaskzInsertI32x4
                | MaskzExtractI32x4
                | MaskzExtractI64x4
                | MaskzExtractI64x2
        )
    }

    fn is_shift(op: IntrinsicOp) -> bool {
        use IntrinsicOp::*;
        matches!(
            op,
            Psllwi512
                | Psrlwi512
                | Psrawi512
                | Psllidi512
                | Psrlidi512
                | Psradi512
                | Psllqi512
                | Psrlqi512
                | Psraqi512
        )
    }

    /// Build the argument list for `op` placing the `places.len()` 512-bit
    /// vector arguments at the exact bit positions of `row.vector_args` and
    /// filling any non-512-bit positions (mask, narrow vector, pointer,
    /// count, immediate) with deterministic auxiliary operands.
    fn build_args(op: IntrinsicOp, places: &[Place], variable_count: bool) -> Vec<Operand> {
        use IntrinsicOp::*;
        let row = signature(op).expect("a row");
        match op {
            InsertI32x4 | InsertI64x2 | InsertI32x8 | InsertI64x4 => vec![
                Operand::Value(Value(0)),
                Operand::Value(Value(AUX0)),
                Operand::Const(IrConst::I64(1)),
            ],
            ExtractI32x4 | ExtractI64x2 | ExtractI32x8 | ExtractI64x4 => {
                vec![Operand::Value(Value(0)), Operand::Const(IrConst::I64(1))]
            }
            MaskzLoaduEpi8_512 | MaskzSet1Epi16_512 | MaskzSet1Epi32_512 | MaskzSet1Epi64x512 => {
                vec![Operand::Value(Value(AUX0)), Operand::Value(Value(AUX1))]
            }
            MaskLoaduEpi8_512 => vec![
                Operand::Value(Value(AUX0)),
                Operand::Value(Value(AUX1)),
                Operand::Value(Value(0)),
            ],
            MaskStoreuEpi8_512 => vec![Operand::Value(Value(AUX0)), Operand::Value(Value(0))],
            MaskzMaddubsEpi16_512 => vec![
                Operand::Value(Value(AUX0)),
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
            ],
            MaskzInsertI64x2 | MaskzInsertI32x4 => vec![
                Operand::Value(Value(AUX0)),
                Operand::Value(Value(0)),
                Operand::Value(Value(AUX1)),
                Operand::Const(IrConst::I64(1)),
            ],
            MaskzExtractI32x4 | MaskzExtractI64x4 | MaskzExtractI64x2 => vec![
                Operand::Value(Value(AUX0)),
                Operand::Value(Value(0)),
                Operand::Const(IrConst::I64(1)),
            ],
            Pmovzxbw512 | Pmovzxbd512 | Pmovzxbq512 | Pmovzxwd512 | Pmovzxwq512 | Pmovzxdq512
            | Pmovsxbw512 | Pmovsxbd512 | Pmovsxbq512 | Pmovsxwd512 | Pmovsxwq512 | Pmovsxdq512
            | CvtPs2Pd512 | CvtEp32_2Pd512 | BroadcastI32x4 | BroadcastI64x2 | BroadcastI32x8
            | BroadcastI64x4 | Zext128to512 | Cast128to512 | Cast256to512 => {
                vec![Operand::Value(Value(AUX0))]
            }
            _ => {
                debug_assert_eq!(
                    u32::from(row.vector_args),
                    (1u32 << places.len()) - 1,
                    "{op:?}: unexpected vector_args layout"
                );
                let mut args: Vec<Operand> = (0..places.len() as u32)
                    .map(|value| Operand::Value(Value(value)))
                    .collect();
                if variable_count {
                    args.push(Operand::Value(Value(COUNT)));
                } else {
                    args.push(Operand::Const(IrConst::I64(3)));
                }
                args
            }
        }
    }

    /// Emit `op` with its vector arguments in `places` and its result in
    /// `dest`, and return the text.
    fn emit(
        op: IntrinsicOp,
        places: &[Place],
        dest: Option<Place>,
        variable_count: bool,
    ) -> String {
        let row = signature(op).expect("a row");
        let narrow_dest = writes_narrow_or_raw_dest(op);
        let dest_place = if row.writes_dest {
            dest
        } else if narrow_dest {
            Some(Place::Memory)
        } else {
            None
        };
        let mut cg = codegen(places, dest_place);
        let args = build_args(op, places, variable_count);
        let dest_ptr = (row.writes_dest || narrow_dest).then_some(Value(DEST));
        assert!(
            cg.emit_simd_op(&None, &op, &dest_ptr, &args),
            "{op:?} is not handled by emit_simd_op"
        );
        cg.state.out.buf.clone()
    }

    /// What the operation left where its result goes.
    fn result(op: IntrinsicOp, machine: &Machine, dest: Option<Place>) -> String {
        if writes_narrow_or_raw_dest(op) {
            assert_eq!(
                machine.memory.len(),
                1,
                "{op:?}: one store of the narrow/masked result: {:?}",
                machine.memory
            );
            return machine.memory[0].1.clone();
        }
        if !signature(op).expect("a row").writes_dest {
            // A mask or horizontal sum in the accumulator.
            return machine.holds("rax");
        }
        match dest.expect("a destination") {
            Place::Home(register) => machine.holds(&format!("v{register}")),
            Place::Memory => {
                let slot = format!("{}(", slot_of(DEST));
                let stores: Vec<&(String, String)> = machine
                    .memory
                    .iter()
                    .filter(|(place, _)| place.starts_with(&slot))
                    .collect();
                assert_eq!(
                    stores.len(),
                    1,
                    "{op:?}: one store of the result: {:?}",
                    machine.memory
                );
                stores[0].1.clone()
            }
        }
    }

    /// The name of what argument `value` holds when it is in `place`.
    fn leaf(cg: &X86Codegen, value: u32, place: Place) -> String {
        match place {
            Place::Home(register) => format!("in(v{register})"),
            Place::Memory => format!("[{}]", cg.slot_ref(slot_of(value))),
        }
    }

    /// Every way to put `count` arguments: each in its own memory, or in a
    /// register that an earlier argument may already be in (two arguments
    /// in one register are one object, or two that hold the same value).
    fn layouts(count: usize) -> Vec<Vec<Place>> {
        let mut out: Vec<Vec<Place>> = vec![Vec::new()];
        for _ in 0..count {
            let mut next = Vec::new();
            for layout in &out {
                let used = layout
                    .iter()
                    .filter_map(|place| match place {
                        Place::Home(register) => Some(*register),
                        Place::Memory => None,
                    })
                    .max()
                    .map_or(16, |highest| highest + 1);
                let mut with = layout.clone();
                with.push(Place::Memory);
                next.push(with);
                for register in 16..=used {
                    let mut with = layout.clone();
                    with.push(Place::Home(register));
                    next.push(with);
                }
            }
            out = next;
        }
        out
    }

    /// `emit_evex_copy_512` has no case it cannot do: each end is taken
    /// from where it is, and with both in memory the 64 bytes go through
    /// the scratch register.
    #[test]
    fn a_copy_takes_each_end_from_where_it_is() {
        for (from, to) in [
            (Place::Memory, Place::Memory),
            (Place::Memory, Place::Home(17)),
            (Place::Home(16), Place::Memory),
            (Place::Home(16), Place::Home(17)),
            (Place::Home(16), Place::Home(16)),
        ] {
            let mut cg = codegen(&[from], Some(to));
            cg.emit_evex_copy_512(&Value(DEST), &Operand::Value(Value(0)));
            let text = cg.state.out.buf.clone();
            let machine = Machine::run(&text);
            let got = match to {
                Place::Home(register) => machine.holds(&format!("v{register}")),
                Place::Memory => {
                    let slot = format!("{}(", slot_of(DEST));
                    let stores: Vec<&(String, String)> = machine
                        .memory
                        .iter()
                        .filter(|(place, _)| place.starts_with(&slot))
                        .collect();
                    assert_eq!(stores.len(), 1, "{from:?} -> {to:?}: one store:\n{text}");
                    stores[0].1.clone()
                }
            };
            assert_eq!(got, leaf(&cg, 0, from), "{from:?} -> {to:?}:\n{text}");
            let instructions = text.lines().filter(|line| !line.trim().is_empty()).count();
            let expected = match (from, to) {
                (Place::Memory, Place::Memory) => 2,
                (Place::Home(a), Place::Home(b)) if a == b => 0,
                _ => 1,
            };
            assert_eq!(instructions, expected, "{from:?} -> {to:?}:\n{text}");
        }
    }

    #[test]
    fn the_layouts_are_the_set_partitions_with_memory() {
        assert_eq!(layouts(0).len(), 1);
        assert_eq!(layouts(1).len(), 2);
        assert_eq!(layouts(2).len(), 5);
        assert_eq!(layouts(3).len(), 15);
    }

    #[test]
    fn the_machine_reads_what_the_emitters_write() {
        let machine = Machine::run(
            "    vmovdqu64 -64(%rbp), %zmm0\n    vpaddd %zmm17, %zmm0, %zmm16\n    vmovdqa64 %zmm16, %zmm1\n    \
             vpternlogd $150, %zmm1, %zmm17, %zmm18\n    vmovdqu64 %zmm18, -128(%rbp)\n    vpxord %zmm2, \
             %zmm2, %zmm2\n    vmovd %eax, %xmm1\n    leaq -192(%rbp), %rax\n    vmovdqu64 (%rax), %zmm3\n",
        );
        assert_eq!(machine.holds("v16"), "vpaddd(in(v17), [-64(%rbp)])");
        assert_eq!(machine.holds("v17"), "in(v17)");
        assert_eq!(
            machine.memory,
            [(
                "-128(%rbp)".to_string(),
                "vpternlogd($150, vpaddd(in(v17), [-64(%rbp)]), in(v17), in(v18))".to_string()
            )]
        );
        assert_eq!(machine.holds("v2"), "vpxord(in(v2), in(v2))");
        // The low part of a register is the register.
        assert_eq!(machine.holds("v1"), "vmovd(in(rax))");
        // An address in a register names the memory.
        assert_eq!(machine.holds("v3"), "[-192(%rbp)]");
    }

    #[test]
    fn every_signature_holds_for_its_emitter() {
        let mut runs = 0usize;
        for op in signature_ops() {
            // No source and no value to follow: `zero_is_the_idiom_on_the_destination`.
            if op == IntrinsicOp::Setzero512 {
                continue;
            }
            let row = signature(op).expect("a row");
            let count = row.vector_args.count_ones() as usize;
            let narrow_dest = writes_narrow_or_raw_dest(op);
            let non_512 = has_non_512_operands(op);
            for variable_count in [false, true] {
                if variable_count && !is_shift(op) {
                    continue;
                }
                // What the operation computes, from the path without homes.
                let all_memory = vec![Place::Memory; count];
                let text = emit(op, &all_memory, Some(Place::Memory), variable_count);
                let machine = Machine::run(&text);
                let reference = result(op, &machine, Some(Place::Memory));
                let names = codegen(&all_memory, Some(Place::Memory));
                let rename = |expression: &str, places: &[Place]| {
                    let mut out = expression.to_string();
                    // Through a spelling no leaf has, so that no renamed
                    // leaf is renamed again.
                    for value in 0..count as u32 {
                        out =
                            out.replace(&leaf(&names, value, Place::Memory), &format!("<{value}>"));
                    }
                    for value in 0..count as u32 {
                        out = out.replace(
                            &format!("<{value}>"),
                            &leaf(&names, value, places[value as usize]),
                        );
                    }
                    out
                };
                for value in 0..count as u32 {
                    assert!(
                        reference.contains(&leaf(&names, value, Place::Memory)),
                        "{op:?}: argument {value} is not in `{reference}`:\n{text}"
                    );
                }
                // The other order of a commutative pair: the path without
                // homes is asked which pairs those are.
                let swapped = (count == 2).then(|| {
                    rename(&reference, &all_memory)
                        .replace(&leaf(&names, 0, Place::Memory), "<a>")
                        .replace(
                            &leaf(&names, 1, Place::Memory),
                            &leaf(&names, 0, Place::Memory),
                        )
                        .replace("<a>", &leaf(&names, 1, Place::Memory))
                });

                let mut fewest = usize::MAX;
                for places in layouts(count) {
                    let homes: Vec<u8> = places
                        .iter()
                        .filter_map(|place| match place {
                            Place::Home(register) => Some(*register),
                            Place::Memory => None,
                        })
                        .collect();
                    let mut dests = vec![Place::Home(20), Place::Memory];
                    dests.extend(homes.iter().map(|register| Place::Home(*register)));
                    dests.dedup();
                    if !row.writes_dest {
                        dests.truncate(1);
                    }
                    for dest in dests {
                        if homes.is_empty() && dest == Place::Memory {
                            continue;
                        }
                        let text = emit(op, &places, Some(dest), variable_count);
                        let machine = Machine::run(&text);
                        let got = result(op, &machine, Some(dest));
                        let want = rename(&reference, &places);
                        let commuted = swapped.as_ref().map(|other| rename(other, &places));
                        let context = format!("{op:?} {places:?} -> {dest:?}:\n{text}");
                        // The first half of the row: the value.
                        if got != want {
                            let legacy_swaps = {
                                // The path without homes puts a commutative
                                // pair the other way round than `inst b, a`.
                                let legacy =
                                    emit(op, &all_memory, Some(Place::Memory), variable_count);
                                legacy.lines().any(|line| {
                                    line.contains(&format!(
                                        "{}, %zmm1, %zmm0",
                                        names.slot_ref(slot_of(0))
                                    ))
                                })
                            };
                            assert!(
                                legacy_swaps && commuted.as_deref() == Some(got.as_str()),
                                "wrong value: `{got}`, expected `{want}`\n{context}"
                            );
                        }
                        // The second half: every source is read before
                        // anything it lives in is written, so the other
                        // objects are what they were.
                        let own = match dest {
                            Place::Home(register) if row.writes_dest => Some(register),
                            _ => None,
                        };
                        for register in 16..32u8 {
                            if Some(register) != own {
                                assert_eq!(
                                    machine.holds(&format!("v{register}")),
                                    format!("in(v{register})"),
                                    "%zmm{register} is not the destination\n{context}"
                                );
                            }
                        }
                        // Nothing is stored but a result that lives in memory.
                        let stores = machine.memory.len();
                        let expected =
                            usize::from((row.writes_dest && dest == Place::Memory) || narrow_dest);
                        assert_eq!(stores, expected, "stores\n{context}");
                        // Pure 512-bit ops with registers alone name no memory and no scratch.
                        if !non_512
                            && homes.len() == count
                            && matches!(dest, Place::Home(_))
                            && !variable_count
                        {
                            let scratch = text.lines().any(|line| {
                                operands(line.trim().split_once(' ').map_or("", |(_, rest)| rest))
                                    .iter()
                                    .any(|operand| match register(operand) {
                                        Some(name) => name
                                            .strip_prefix('v')
                                            .and_then(|number| number.parse::<u8>().ok())
                                            .is_some_and(|number| number < 16),
                                        None => operand.contains('('),
                                    })
                            });
                            // A destination that some sources are in and
                            // the tied one may not be is the one case that
                            // needs a third register.
                            if scratch {
                                let inside =
                                    homes.iter().filter(|home| Some(**home) == own).count();
                                assert!(
                                    count == 3 && inside > 0 && inside < homes.len(),
                                    "a scratch register or memory\n{context}"
                                );
                            }
                            fewest = fewest
                                .min(text.lines().filter(|line| !line.trim().is_empty()).count());
                        }
                        runs += 1;
                    }
                }
                if !non_512 && !variable_count && count > 0 {
                    // One instruction where the registers allow it; a mask
                    // also has to reach the general register.
                    let limit = if row.writes_dest { 1 } else { 3 };
                    assert!(fewest <= limit, "{op:?}: {fewest} instructions at best");
                }
                if let (Some(tied), false) = (row.tied, variable_count) {
                    if count == 3 {
                        // The row says which argument the instruction computes
                        // in: with the result in that argument's register it
                        // is the instruction alone, anywhere else a move more.
                        let places = [Place::Home(16), Place::Home(17), Place::Home(18)];
                        for (dest, lines) in [(16 + tied, 1), (20, 2)] {
                            let text = emit(op, &places, Some(Place::Home(dest)), false);
                            assert_eq!(
                                text.lines().count(),
                                lines,
                                "{op:?} -> %zmm{dest}:\n{text}"
                            );
                            assert!(!text.contains("%zmm0"), "{op:?} -> %zmm{dest}:\n{text}");
                        }
                    } else if count == 1 {
                        // Single-vector tied op (e.g. MaskLoaduEpi8_512): in-place
                        // destination avoids copying `old`.
                        let places = [Place::Home(16)];
                        let in_place = emit(op, &places, Some(Place::Home(16)), false);
                        let moved = emit(op, &places, Some(Place::Home(20)), false);
                        assert!(
                            !in_place.contains("vmovdqa64"),
                            "{op:?} in-place should not copy:\n{in_place}"
                        );
                        assert!(
                            moved.contains("vmovdqa64 %zmm16, %zmm20"),
                            "{op:?} out-of-place should copy old:\n{moved}"
                        );
                    }
                }
            }
        }
        // Every row in every layout: the loops above are not empty.
        assert!(runs >= 2100, "{runs} runs");
    }

    #[test]
    fn zero_is_the_idiom_on_the_destination() {
        let text = |dest: Place| emit(IntrinsicOp::Setzero512, &[], Some(dest), false);
        assert_eq!(
            text(Place::Home(18)).trim(),
            "vpxorq %zmm18, %zmm18, %zmm18"
        );
        let cg = codegen(&[], Some(Place::Memory));
        let through_memory: Vec<String> = text(Place::Memory)
            .lines()
            .map(|line| line.trim().to_string())
            .collect();
        assert_eq!(
            through_memory,
            [
                "vpxorq %zmm0, %zmm0, %zmm0".to_string(),
                format!("vmovdqu64 %zmm0, {}", cg.slot_ref(slot_of(DEST)))
            ]
        );
    }

    /// A copy between two objects in one register is no instruction; any
    /// other copy is one move.
    #[test]
    fn a_copy_is_at_most_a_move() {
        let text = |from: Place, to: Place| emit(IntrinsicOp::Loadu512, &[from], Some(to), false);
        assert_eq!(text(Place::Home(16), Place::Home(16)), "");
        assert_eq!(
            text(Place::Home(16), Place::Home(17)).trim(),
            "vmovdqa64 %zmm16, %zmm17"
        );
        let cg = codegen(&[Place::Memory], Some(Place::Memory));
        assert_eq!(
            text(Place::Memory, Place::Home(17)).trim(),
            format!("vmovdqu64 {}, %zmm17", cg.slot_ref(slot_of(0)))
        );
        assert_eq!(
            text(Place::Home(16), Place::Memory).trim(),
            format!("vmovdqu64 %zmm16, {}", cg.slot_ref(slot_of(DEST)))
        );
        // `Storeu512` is the same copy.
        let store = emit(
            IntrinsicOp::Storeu512,
            &[Place::Home(16)],
            Some(Place::Memory),
            false,
        );
        assert_eq!(store, text(Place::Home(16), Place::Memory));
    }

    /// A register above 15 is outside what `vzeroupper` clears and outside
    /// what a legacy SSE instruction pays a transition for: GCC 16.2 and
    /// Clang 23 emit none behind code that writes only those, and neither
    /// does this back end.
    #[test]
    fn a_write_of_a_home_does_not_ask_for_vzeroupper() {
        let places = [Place::Home(16), Place::Home(17)];
        let mut cg = codegen(&places, Some(Place::Home(18)));
        let args = [Operand::Value(Value(0)), Operand::Value(Value(1))];
        assert!(cg.emit_simd_op(&None, &IntrinsicOp::Paddd512, &Some(Value(DEST)), &args));
        assert_eq!(cg.state.out.buf.trim(), "vpaddd %zmm17, %zmm16, %zmm18");
        assert!(!crate::backend::x86_vzeroupper::writes_wide_register(
            &cg.state.out.buf
        ));
        // The scratch registers are below 16: a source that comes from
        // memory through one of them does.
        let places = [Place::Memory, Place::Memory];
        let mut cg = codegen(&places, Some(Place::Home(18)));
        assert!(cg.emit_simd_op(&None, &IntrinsicOp::Psubd512, &Some(Value(DEST)), &args));
        assert!(cg.state.out.buf.contains("%zmm0"), "{}", cg.state.out.buf);
        assert!(crate::backend::x86_vzeroupper::writes_wide_register(
            &cg.state.out.buf
        ));
    }

    /// A 512-bit mask compare reads its second source where it is: the
    /// register it lives in or its 64 bytes, never a copy in `%zmm1`. With
    /// the first source in a register above 15 nothing below 16 is
    /// written, and nothing asks for `vzeroupper`.
    #[test]
    fn a_mask_compare_reads_its_second_source_where_it_is() {
        const RESULT: u32 = 5;
        let args = [
            Operand::Value(Value(0)),
            Operand::Value(Value(1)),
            Operand::Const(IrConst::I32(1)),
        ];
        let compare = |op: IntrinsicOp, places: &[Place]| {
            let mut cg = codegen(places, None);
            cg.reg_assignments
                .insert(RESULT, crate::backend::regalloc::PhysReg(15));
            assert!(cg.emit_simd_op(&Some(Value(RESULT)), &op, &None, &args));
            let text = cg.state.out.buf.clone();
            let line = text
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with("vpcmp"))
                .unwrap_or_else(|| panic!("no compare:\n{text}"))
                .to_string();
            let wide = crate::backend::x86_vzeroupper::writes_wide_register(&text);
            (line, text, wide)
        };
        let names = codegen(&[], None);
        let slot = |value: u32| names.slot_ref(slot_of(value));
        // A register by its whole name: `%zmm16` names no `%zmm1`.
        let names_register = |text: &str, register: &str| {
            text.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == register)
        };
        let op = IntrinsicOp::CmpEpi32Mask512;

        let (line, text, dirty) = compare(op, &[Place::Memory, Place::Memory]);
        assert_eq!(
            line,
            format!("vpcmpd $1, {}, %zmm0, %k1", slot(1)),
            "{text}"
        );
        assert!(
            text.contains(&format!("vmovdqu64 {}, %zmm0", slot(0))),
            "{text}"
        );
        assert!(!names_register(&text, "zmm1"), "{text}");
        assert!(dirty, "%zmm0 was written");

        let (line, text, dirty) = compare(op, &[Place::Home(16), Place::Memory]);
        assert_eq!(
            line,
            format!("vpcmpd $1, {}, %zmm16, %k1", slot(1)),
            "{text}"
        );
        assert!(
            !names_register(&text, "zmm0") && !names_register(&text, "zmm1"),
            "{text}"
        );
        assert!(!dirty, "no register below 16 was written:\n{text}");

        let (line, text, dirty) = compare(op, &[Place::Memory, Place::Home(17)]);
        assert_eq!(line, "vpcmpd $1, %zmm17, %zmm0, %k1", "{text}");
        assert!(!names_register(&text, "zmm1"), "{text}");
        assert!(dirty);

        let (line, text, dirty) = compare(op, &[Place::Home(16), Place::Home(17)]);
        assert_eq!(line, "vpcmpd $1, %zmm17, %zmm16, %k1", "{text}");
        assert!(
            !text.contains('('),
            "registers alone name no memory:\n{text}"
        );
        assert!(!dirty);

        // One object compared with itself: read twice where it is.
        let same = [args[0], args[0], args[2]];
        let mut cg = codegen(&[Place::Memory], None);
        cg.reg_assignments
            .insert(RESULT, crate::backend::regalloc::PhysReg(15));
        assert!(cg.emit_simd_op(&Some(Value(RESULT)), &op, &None, &same));
        let text = cg.state.out.buf.clone();
        assert!(
            text.contains(&format!("vpcmpd $1, {}, %zmm0, %k1", slot(0))),
            "{text}"
        );

        // The mask leaves through `%rax` into the register of the result.
        let tail: Vec<&str> = text.lines().map(str::trim).rev().take(2).collect();
        assert_eq!(tail, ["movq %rax, %rsi", "kmovw %k1, %eax"], "{text}");
    }

    #[test]
    #[should_panic(expected = "is read ymm")]
    fn reading_a_part_of_a_homed_object_is_refused() {
        let mut cg = codegen(&[Place::Home(16)], None);
        cg.evex_load_arg_to(&Operand::Value(Value(0)), "ymm0");
    }
}

/// The contract `regalloc` relies on when it gives the integer result of a
/// SIMD operation a register (`X86_64_INTEGER_RESULTS`): the emitter takes
/// the operation, writes no register the allocator gives out on the way,
/// and ends by moving `%rax` into the result's register.
#[cfg(test)]
mod integer_result_contract_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::backend::state::StackSlot;
    use crate::backend::x86_common::X86_64_INTEGER_RESULTS;

    const DEST: u32 = 9;

    /// Every spelling of the registers of the allocator's pools: `%rbx`,
    /// `%r12`..`%r15` and `%rbp`; `%r8`..`%r11`, `%rdi`, `%rsi` and `%rdx`.
    /// `%rax` and `%rcx` are the emitters' scratch and are in neither.
    fn is_allocatable(register: &str) -> bool {
        const LEGACY: &[&str] = &[
            "rbx", "ebx", "bx", "bl", "bh", "rbp", "ebp", "bp", "bpl", "rdi", "edi", "di", "dil",
            "rsi", "esi", "si", "sil", "rdx", "edx", "dx", "dl", "dh",
        ];
        LEGACY.contains(&register)
            || register
                .strip_prefix('r')
                .map(|rest| rest.trim_end_matches(['d', 'w', 'b']))
                .and_then(|number| number.parse::<u8>().ok())
                .is_some_and(|number| (8..=15).contains(&number))
    }

    fn arguments(op: IntrinsicOp) -> Vec<Operand> {
        use IntrinsicOp::*;
        let a = Operand::Value(Value(0));
        let b = Operand::Value(Value(1));
        let immediate = Operand::Const(IrConst::I32(1));
        if op.mask_compare_vector_width().is_some() {
            vec![a, b, immediate]
        } else if matches!(op, TestzPs128 | TestzPs256 | Testz128 | AvxTest(_)) {
            vec![a, b]
        } else if matches!(
            op,
            ExtractPs128 | Pextrb128 | Pextrw128 | Pextrd128 | Pextrq128
        ) {
            vec![a, immediate]
        } else {
            vec![a]
        }
    }

    /// The text of `op` with its operands in memory and its result in
    /// `home`.
    fn emitted(op: IntrinsicOp, home: PhysReg) -> String {
        let mut cg = X86Codegen::new();
        cg.state.value_use_counts = vec![1; 10];
        for value in [0, 1] {
            cg.state
                .value_locations
                .insert(value, StackSlot(-64 * (i64::from(value) + 1)));
            cg.state.vector_values.insert(value);
        }
        cg.reg_assignments.insert(DEST, home);
        cg.emit_intrinsic_impl(&Some(Value(DEST)), &op, &None, &arguments(op));
        cg.state.out.buf.clone()
    }

    #[test]
    fn the_names_of_the_pools_are_told_from_the_scratch() {
        for register in [
            "rbx", "r12d", "r15", "bpl", "r8b", "r11w", "esi", "dil", "dx",
        ] {
            assert!(is_allocatable(register), "{register}");
        }
        for register in [
            "rax", "eax", "al", "rcx", "cl", "rsp", "xmm0", "k1", "r16", "r7",
        ] {
            assert!(!is_allocatable(register), "{register}");
        }
    }

    #[test]
    fn every_listed_operation_lands_its_result_in_the_register_it_is_given() {
        assert_eq!(X86_64_INTEGER_RESULTS.len(), 48);
        // %rsi and %r12: one of each pool.
        for (home, name) in [(PhysReg(15), "rsi"), (PhysReg(2), "r12")] {
            let typed_tests = crate::common::avx_test::AVX_TESTS
                .iter()
                .map(|&(_, _, _, test)| IntrinsicOp::AvxTest(test));
            for op in X86_64_INTEGER_RESULTS.iter().copied().chain(typed_tests) {
                assert!(crate::backend::x86_common::x86_64_integer_result_in_accumulator(op));
                let text = emitted(op, home);
                let lines: Vec<&str> = text
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .collect();
                let (landing, body) = lines
                    .split_last()
                    .unwrap_or_else(|| panic!("{op:?} emitted nothing"));
                let forms = [
                    format!("movq %rax, %{name}"),
                    format!("movl %eax, %{}", name32(name)),
                ];
                assert!(
                    forms.iter().any(|form| *landing == form.as_str()),
                    "{op:?} does not end by landing %rax in %{name}:\n{text}"
                );
                assert!(!body.is_empty(), "{op:?} computes nothing:\n{text}");
                for line in body {
                    let written = line.rsplit(',').next().unwrap_or(line).trim();
                    if let Some(register) = written.strip_prefix('%') {
                        assert!(
                            !is_allocatable(register),
                            "{op:?} writes %{register} before it lands:\n{text}"
                        );
                    }
                }
            }
        }
    }

    /// The 32-bit name of a 64-bit register name.
    fn name32(name: &str) -> String {
        match name.strip_prefix('r') {
            Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => format!("{name}d"),
            Some(rest) => format!("e{rest}"),
            None => name.to_string(),
        }
    }
}

#[cfg(test)]
mod f16c_emission_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;
    use crate::backend::state::StackSlot;
    use crate::ir::reexports::IrConst;

    /// Value 0 lives in ymm6 (a register-held source), value 2 in ymm7 (the
    /// destination). Register homes are what makes the operand width visible
    /// in the emitted text.
    fn register_homes() -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.reg_assignments.insert(0, PhysReg(24)); // ymm6
        cg.reg_assignments.insert(2, PhysReg(25)); // ymm7
        cg.reg_assignments.insert(1, PhysReg(26)); // ymm8
        cg.state.vector_values.extend([0, 1, 2]);
        cg.state.value_use_counts = vec![1; 10];
        cg
    }

    fn imm(value: i64) -> Operand {
        Operand::Const(IrConst::I64(value))
    }

    fn assert_three_spilled_bases_follow_masked_loads(out: &str) {
        let x_base = out.find("-128(").expect("load x's spilled base");
        let y_base = out.find("-136(").expect("load y's spilled base");
        let z_base = out.find("-144(").expect("load z's spilled base");
        let x_load = out.find("vmaskmovps").expect("x masked load");
        let y_load = out[x_load + 1..]
            .find("vmaskmovps")
            .map(|offset| x_load + 1 + offset)
            .expect("y masked load");
        let z_load = out[y_load + 1..]
            .find("vmaskmovps")
            .map(|offset| y_load + 1 + offset)
            .expect("z masked load");
        assert!(x_base < x_load, "{out}");
        assert!(x_load < y_base && y_base < y_load, "{out}");
        assert!(y_load < z_base && z_base < z_load, "{out}");
    }

    /// Masked-memory test setup: the mask and value in vector homes
    /// (ymm6/ymm7), the stream base in `%rdi`.
    fn maskmov_homes() -> X86Codegen {
        let mut cg = register_homes();
        cg.reg_assignments.insert(3, PhysReg(14)); // rdi
        cg
    }

    /// Force the fused select emitters through their stack-backed mask
    /// fallbacks: both masks are stack-homed and every claimable YMM bank is
    /// occupied by another live assignment, matching the allocator's spill shape.
    fn maskmov_no_free_ymm_homes() -> X86Codegen {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.reg_assignments.insert(2, PhysReg(25)); // ymm7, destination
        cg.reg_assignments.insert(3, PhysReg(14)); // rdi, stream base
        for bank in 2..16u8 {
            if bank != 7 {
                cg.reg_assignments
                    .insert(100 + u32::from(bank), PhysReg(18 + bank));
            }
        }
        cg.state.vector_values.extend([0, 1, 2]);
        cg.state.value_locations.insert(0, StackSlot(-32));
        cg.state.value_locations.insert(1, StackSlot(-64));
        cg.state.value_locations.insert(2, StackSlot(-96));
        cg
    }

    /// The AVX1 load form is `vmaskmovps MEM, %mask, %dst` (AT&T, pinned
    /// against gcc 16.2 -mavx2): mask second, result last.  The stream
    /// addressing convention (base + byte offset, constant disp folded)
    /// must reach the SIB operand without materialising `base+off`.  The
    /// mask rides its ALLOCATED home register (`register_homes` gives
    /// Value(0) %ymm6) and is claimed there for the paired store.
    #[test]
    fn maskmov_load_256_keeps_stream_addressing_and_vex_spelling() {
        let mut cg = maskmov_homes();
        cg.emit_avx_maskmov(
            &IntrinsicOp::MaskLoadPs256,
            &Some(Value(2)),
            &None,
            &[Operand::Value(Value(0)), Operand::Value(Value(3)), imm(0)],
        );
        let out = &cg.state.out.buf;
        assert!(
            out.lines()
                .any(|l| l.trim_start().starts_with("vmaskmovps")
                    && l.contains("(%rdi), %ymm6, %ymm0")),
            "{out}"
        );
        assert!(
            !out.contains("%k1"),
            "vmaskmov must not use EVEX opmasks: {out}"
        );
    }

    /// A MaskLoad result with exactly one adjacent packed-compare consumer
    /// stays in the scratch pair: resolve it into the RHS register BEFORE
    /// the compare emitter retires scratch forwarding, so its unused slot is
    /// never written or read back. This is the mixed-short-circuit guard's
    /// inner compare shape.
    #[test]
    fn deferred_maskload_rhs_is_consumed_without_a_stack_round_trip() {
        let mut cg = maskmov_homes();
        cg.state.vector_values.extend([4, 5]);
        cg.state.value_locations.insert(4, StackSlot(-32));
        cg.state.value_locations.insert(5, StackSlot(-64));
        cg.state.vector_defer_values.insert(4);

        cg.emit_intrinsic_impl(
            &Some(Value(4)),
            &IntrinsicOp::MaskLoadPs256,
            &None,
            &[Operand::Value(Value(0)), Operand::Value(Value(3)), imm(0)],
        );
        assert_eq!(
            cg.state.pending_vec_store,
            Some((4, "ymm0", true)),
            "the masked load's single-use result should be deferred"
        );

        cg.emit_intrinsic_impl(
            &Some(Value(5)),
            &IntrinsicOp::VecCmpF32x8,
            &None,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(4)),
                Operand::Const(IrConst::I32(1)),
            ],
        );

        let out = &cg.state.out.buf;
        assert!(cg.state.pending_vec_store.is_none(), "{out}");
        assert!(
            out.contains("vmovdqa %ymm0, %ymm1"),
            "the pending RHS must be moved directly from scratch into the compare's RHS register: {out}"
        );
        assert!(
            !out.contains("vmovdqu %ymm0, -32(%rsp)"),
            "the dead masked-load home must not be written: {out}"
        );
        assert!(
            !out.contains("-32(%rsp), %ymm1"),
            "the masked-load home must not be read back: {out}"
        );
    }

    /// The AVX1 store form is `vmaskmovps %src, %mask, MEM`: value first,
    /// mask second, memory last.  An all-false mask performs no memory
    /// operation at all, which is what the hardware guarantees and the
    /// semantic contract requires.
    #[test]
    fn maskmov_store_256_puts_value_before_mask_before_memory() {
        let mut cg = maskmov_homes();
        cg.emit_avx_maskmov(
            &IntrinsicOp::MaskStorePs256,
            &None,
            &Some(Value(3)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
        let out = &cg.state.out.buf;
        assert!(
            out.lines()
                .any(|l| l.trim_start().starts_with("vmaskmovps")
                    && l.contains("%ymm0, %ymm1, (%rdi)")),
            "{out}"
        );
    }

    /// 128-bit twin: xmm spelling, same operand order.  `vpmaskmovq` is the
    /// AVX2 integer-64 form and must keep its own mnemonic.
    #[test]
    fn maskmov_128_forms_use_xmm_and_the_integer_mnemonics() {
        let mut cg = maskmov_homes();
        cg.emit_avx_maskmov(
            &IntrinsicOp::MaskLoadPd128,
            &Some(Value(2)),
            &None,
            &[Operand::Value(Value(0)), Operand::Value(Value(3)), imm(0)],
        );
        cg.emit_avx_maskmov(
            &IntrinsicOp::MaskStoreQ128,
            &None,
            &Some(Value(3)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
        let out = &cg.state.out.buf;
        assert!(
            out.lines()
                .any(|l| l.trim_start().starts_with("vmaskmovpd")
                    && l.contains("(%rdi), %xmm1, %xmm0")),
            "{out}"
        );
        assert!(
            out.lines()
                .any(|l| l.trim_start().starts_with("vpmaskmovq")
                    && l.contains("%xmm0, %xmm1, (%rdi)")),
            "{out}"
        );
    }

    /// The compact `[ptr, mask]` / `[mask, value]` forms (the C intrinsic
    /// order) address through `(%rax)` with no stream operands.
    #[test]
    fn maskmov_compact_forms_address_through_rax() {
        let mut cg = maskmov_homes();
        cg.emit_avx_maskmov(
            &IntrinsicOp::MaskLoadD256,
            &Some(Value(2)),
            &None,
            &[Operand::Value(Value(3)), Operand::Value(Value(0))],
        );
        cg.emit_avx_maskmov(
            &IntrinsicOp::MaskStoreD256,
            &None,
            &Some(Value(3)),
            &[Operand::Value(Value(0)), Operand::Value(Value(1))],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vpmaskmovd (%rax), %ymm1, %ymm0"), "{out}");
        assert!(out.contains("vpmaskmovd %ymm0, %ymm1, (%rax)"), "{out}");
    }

    /// Routing pin: `emit_intrinsic_impl` must catch the masked-memory
    /// family through `op.vmaskmov_form()` (the `emit_avx_maskmov` route)
    /// BEFORE the `emit_simd_op` fallback.  A regression here reaches the
    /// loud "unhandled" diagnostic (compile ICE) or, worse, treats the
    /// address as the load destination.
    #[test]
    fn emit_intrinsic_impl_routes_the_maskmov_family() {
        let mut cg = maskmov_homes();
        cg.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::MaskLoadPs256,
            &None,
            &[Operand::Value(Value(0)), Operand::Value(Value(3)), imm(0)],
        );
        cg.emit_intrinsic_impl(
            &None,
            &IntrinsicOp::MaskStorePs256,
            &Some(Value(3)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vmaskmovps (%rdi), %ymm6, %ymm0"), "{out}");
        assert!(out.contains("vmaskmovps %ymm0, %ymm6, (%rdi)"), "{out}");
    }

    /// A map comparison emits a canonical all-zero/all-ones predicate. The
    /// quiet ordered-equality self-compare sees zero as equal and all-ones as
    /// NaN, producing the exact complement in one instruction. Keep the
    /// predicate width paired with the masked-load element width.
    #[test]
    fn select_maskload_inverts_canonical_predicates_with_one_self_compare() {
        for (op, mnemonic, compare) in [
            (IntrinsicOp::SelMaskLoadPs256, "vmaskmovps", "vcmpps $0,"),
            (IntrinsicOp::SelMaskLoadPd256, "vmaskmovpd", "vcmppd $0,"),
            (IntrinsicOp::SelMaskLoadD256, "vpmaskmovd", "vcmpps $0,"),
            (IntrinsicOp::SelMaskLoadQ256, "vpmaskmovq", "vcmppd $0,"),
        ] {
            let mut cg = maskmov_homes();
            cg.avx2_enabled = true;
            cg.emit_avx_sel_maskload(
                &op,
                &Some(Value(2)),
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(3)),
                    Operand::Value(Value(3)),
                    imm(0),
                ],
            );
            let out = &cg.state.out.buf;
            assert_eq!(out.matches(mnemonic).count(), 2, "{out}");
            assert!(out.contains(compare), "{out}");
            assert!(!out.contains("vpcmpeqd"), "{out}");
            assert!(!out.contains("vxorps"), "{out}");
        }
    }

    #[test]
    fn select_maskload_parked_tier_uses_the_same_one_instruction_inversion() {
        let mut cg = maskmov_no_free_ymm_homes();
        cg.emit_avx_sel_maskload(
            &IntrinsicOp::SelMaskLoadPs256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vcmpps $0,"), "{out}");
        assert!(!out.contains("vpcmpeqd"), "{out}");
        assert!(!out.contains("vxorps"), "{out}");
    }

    /// The fused three-way nested select computes disjoint path masks,
    /// performs three fault-safe reads and ORs their zero-filled lane values.
    /// The common F32/F64 and D/Q forms must keep their own mask-load opcode
    /// and self-compare width for the final `~outer` path mask.
    #[test]
    fn nested_select_maskload_fusion_uses_three_masked_reads_and_two_ors() {
        for (op, mnemonic, compare) in [
            (IntrinsicOp::SelMaskLoad3Ps256, "vmaskmovps", "vcmpps $0,"),
            (IntrinsicOp::SelMaskLoad3Pd256, "vmaskmovpd", "vcmppd $0,"),
            (IntrinsicOp::SelMaskLoad3D256, "vpmaskmovd", "vcmpps $0,"),
            (IntrinsicOp::SelMaskLoad3Q256, "vpmaskmovq", "vcmppd $0,"),
        ] {
            let mut cg = maskmov_homes();
            cg.avx2_enabled = true;
            cg.emit_avx_sel_maskload3(
                &op,
                &Some(Value(2)),
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Value(Value(3)),
                    Operand::Value(Value(3)),
                    Operand::Value(Value(3)),
                    imm(0),
                ],
            );
            let out = &cg.state.out.buf;
            assert_eq!(
                out.matches(&format!("{} (%rdi)", mnemonic)).count(),
                3,
                "{out}"
            );
            assert_eq!(out.matches("vpor ").count(), 2, "{out}");
            let x_mask = out
                .find("vpand %ymm8, %ymm6, %ymm0")
                .expect("outer & inner mask");
            let y_mask = out
                .find("vpandn %ymm6, %ymm8, %ymm1")
                .expect("outer & ~inner mask");
            let first_load = out.find(mnemonic).expect("first masked load");
            assert!(x_mask < y_mask && y_mask < first_load, "{out}");
            assert!(out.contains(compare), "{out}");
            assert!(!out.contains("vpcmpeqd"), "{out}");
            assert!(!out.contains("vxorps"), "{out}");
            assert!(out.contains("vmovdqa %ymm0, %ymm7"), "{out}");
            assert!(
                !out.lines().any(|line| {
                    line.contains("vmov") && (line.contains("(%rsp)") || line.contains("(%rbp)"))
                }),
                "fused op must not home intermediate vector values: {out}"
            );
        }
    }

    #[test]
    fn nested_select_maskload_fusion_materializes_each_spilled_base_before_its_load() {
        let mut cg = maskmov_homes();
        cg.avx2_enabled = true;
        cg.reg_assignments.remove(&3);
        cg.state.value_locations.insert(3, StackSlot(-128));
        cg.state.value_locations.insert(4, StackSlot(-136));
        cg.state.value_locations.insert(5, StackSlot(-144));
        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(4)),
                Operand::Value(Value(5)),
                imm(0),
            ],
        );

        assert_three_spilled_bases_follow_masked_loads(&cg.state.out.buf);
    }

    #[test]
    fn nested_select_maskload_homed_fallback_materializes_each_spilled_base_before_its_load() {
        let mut cg = maskmov_no_free_ymm_homes();
        cg.reg_assignments.remove(&3);
        cg.state.value_locations.insert(3, StackSlot(-128));
        cg.state.value_locations.insert(4, StackSlot(-136));
        cg.state.value_locations.insert(5, StackSlot(-144));
        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(4)),
                Operand::Value(Value(5)),
                imm(0),
            ],
        );

        assert_three_spilled_bases_follow_masked_loads(&cg.state.out.buf);
    }

    #[test]
    #[should_panic(expected = "SelMaskLoad3* uses 256-bit integer path-mask ops and requires AVX2")]
    fn nested_select_maskload_fusion_rejects_avx1_codegen_even_for_float() {
        let mut cg = maskmov_homes();
        assert!(!cg.avx2_enabled);
        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
    }

    #[test]
    fn nested_select_outer_mask_is_parked_across_its_second_compare() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.reg_assignments.insert(1, PhysReg(24)); // ymm6, lhs
        cg.reg_assignments.insert(2, PhysReg(25)); // ymm7, rhs
        cg.reg_assignments.insert(3, PhysReg(26)); // ymm8, compare result
        cg.state.vector_values.extend([0, 1, 2, 3]);
        cg.state.value_locations.insert(0, StackSlot(-32));
        cg.state.vector_defer_values.insert(0);
        cg.state.pending_vec_store = Some((0, "ymm0", true));
        cg.state.vec_last_store_slot = Some(-32);
        cg.state.vec_last_store_val = Some(0);
        cg.state.vec_last_store_reg = true;
        cg.state.vec_last_store_reg_name = Some("ymm0");

        cg.emit_intrinsic_impl(
            &Some(Value(3)),
            &IntrinsicOp::VecCmpF32x8,
            &None,
            &[Operand::Value(Value(1)), Operand::Value(Value(2)), imm(1)],
        );

        let out = &cg.state.out.buf;
        assert_eq!(
            out.lines().next().map(str::trim),
            Some("vmovdqa %ymm0, %ymm15"),
            "the outer mask is moved to a free bank before the compare:\n{out}"
        );
        assert!(cg.state.pending_vec_store.is_none(), "{out}");
        assert_eq!(cg.state.vec_live_ymm(0), Some("ymm15"), "{out}");
        assert!(
            !out.contains("vmovdqu %ymm0, -32(%rbp)") && !out.contains("vmovdqu %ymm0, -32(%rsp)"),
            "the compare must not publish the mask to its stack home:\n{out}"
        );
        assert!(
            out.contains("vcmpps"),
            "the following compare is emitted:\n{out}"
        );
    }

    #[test]
    fn nested_select_consumes_inner_pending_mask_with_one_free_bank() {
        let mut cg = X86Codegen::new();
        cg.avx2_enabled = true;
        cg.reg_assignments.insert(2, PhysReg(25)); // ymm7, result
        cg.reg_assignments.insert(3, PhysReg(14)); // rdi, stream base
        for bank in 2..16u8 {
            if bank != 7 && bank != 14 && bank != 15 {
                cg.reg_assignments
                    .insert(100 + u32::from(bank), PhysReg(18 + bank));
            }
        }
        cg.state.vector_values.extend([0, 1, 2, 3]);
        cg.state.value_locations.insert(0, StackSlot(-32));
        cg.state.value_locations.insert(1, StackSlot(-64));
        cg.state.vec_claim_live_reg(0, "ymm15");
        cg.state.pending_vec_store = Some((1, "ymm0", true));
        cg.state.vector_defer_values.insert(1);
        cg.state.vec_last_store_slot = Some(-64);
        cg.state.vec_last_store_val = Some(1);
        cg.state.vec_last_store_reg = true;
        cg.state.vec_last_store_reg_name = Some("ymm0");

        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );

        let out = &cg.state.out.buf;
        assert!(cg.state.pending_vec_store.is_none(), "{out}");
        assert!(out.contains("vmovdqa %ymm0, %ymm14"), "{out}");
        assert!(
            !out.contains("-64(%rbp)") && !out.contains("-64(%rsp)"),
            "the deferred inner mask should use the sole free bank, not its home:\n{out}"
        );
        assert_eq!(out.matches("vmaskmovps").count(), 3, "{out}");
    }

    #[test]
    fn nested_select_fusion_consumes_a_deferred_predicate_before_homing() {
        for pending in [0, 1] {
            let mut cg = maskmov_homes();
            cg.avx2_enabled = true;
            cg.reg_assignments.remove(&pending);
            let slot = if pending == 0 { -32 } else { -64 };
            cg.state
                .value_locations
                .insert(pending, crate::backend::state::StackSlot(slot));
            cg.state.pending_vec_store = Some((pending, "ymm0", true));
            cg.state.vec_last_store_slot = Some(slot);
            cg.state.vec_last_store_val = Some(pending);
            cg.state.vec_last_store_reg = true;
            cg.state.vec_last_store_reg_name = Some("ymm0");

            cg.emit_avx_sel_maskload3(
                &IntrinsicOp::SelMaskLoad3Ps256,
                &Some(Value(2)),
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Value(Value(3)),
                    Operand::Value(Value(3)),
                    Operand::Value(Value(3)),
                    imm(0),
                ],
            );

            let out = &cg.state.out.buf;
            assert!(cg.state.pending_vec_store.is_none(), "{out}");
            assert_eq!(out.matches("vmaskmovps").count(), 3, "{out}");
            assert_eq!(out.matches("vpor ").count(), 2, "{out}");
            assert!(
                !out.contains(&format!("{}(%rsp)", slot))
                    && !out.contains(&format!("{}(%rbp)", slot)),
                "the consumed predicate must not be published to its home: {out}"
            );
        }
    }

    #[test]
    fn nested_select_fusion_commits_pending_predicate_before_homed_fallback() {
        let mut cg = maskmov_no_free_ymm_homes();
        let slot = -64;
        cg.state.pending_vec_store = Some((1, "ymm0", true));
        cg.state.vec_last_store_slot = Some(slot);
        cg.state.vec_last_store_val = Some(1);
        cg.state.vec_last_store_reg = true;
        cg.state.vec_last_store_reg_name = Some("ymm0");

        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );

        let out = &cg.state.out.buf;
        assert!(cg.state.pending_vec_store.is_none(), "{out}");
        let home = format!("{slot}(");
        let publish = out
            .find(&format!("vmovdqu %ymm0, {home}"))
            .expect("pending predicate is committed before the fallback reads its home");
        let consume = out
            .find(&format!("vmovdqu {home}"))
            .unwrap_or_else(|| panic!("fallback reloads the committed predicate:\n{out}"));
        assert!(publish < consume, "{out}");
        assert_eq!(out.matches("vmaskmovps").count(), 3, "{out}");
    }

    #[test]
    fn nested_select_maskload_fusion_inverts_outer_mask_with_one_compare() {
        let mut cg = maskmov_homes();
        cg.avx2_enabled = true;
        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vcmpps $0, %ymm6, %ymm6, %ymm1"), "{out}");
        assert!(!out.contains("vpcmpeqd"), "{out}");
        assert!(!out.contains("vxorps"), "{out}");
    }

    #[test]
    fn nested_select_maskload_fusion_homed_fallback_is_three_masked_reads() {
        let mut cg = maskmov_no_free_ymm_homes();
        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
        let out = &cg.state.out.buf;
        assert_eq!(out.matches("vmaskmovps").count(), 3, "{out}");
        assert!(out.contains("vpand %ymm1, %ymm0, %ymm0"), "{out}");
        assert!(out.contains("vpandn %ymm0, %ymm1, %ymm0"), "{out}");
        assert!(out.contains("vcmpps $0, %ymm0, %ymm0, %ymm1"), "{out}");
        assert!(out.contains("vpor %ymm1, %ymm7, %ymm7"), "{out}");
        assert!(!out.contains("vpcmpeqd"), "{out}");
        assert!(!out.contains("vxorps"), "{out}");
        assert!(!out.contains("vblendvps"), "{out}");
    }

    /// With one free bank and two spilled masks, skip the dead partial-mask
    /// copy and go directly to the stack-backed lowering.
    #[test]
    fn nested_select_maskload_falls_back_when_only_one_mask_bank_is_free() {
        let mut cg = maskmov_no_free_ymm_homes();
        cg.reg_assignments.remove(&105); // leave only ymm5 free; two masks are needed
        cg.emit_avx_sel_maskload3(
            &IntrinsicOp::SelMaskLoad3Ps256,
            &Some(Value(2)),
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );

        let out = &cg.state.out.buf;
        assert_eq!(out.matches("vmaskmovps").count(), 3, "{out}");
        assert!(
            !out.contains("%ymm5"),
            "the insufficient bank must not receive a dead partial-mask copy:\n{out}"
        );
    }

    #[test]
    fn nested_select_homed_fallback_reports_missing_homes_before_emitting() {
        for (missing, expected) in [
            ("outer", "direct outer-mask home"),
            ("inner", "direct inner-mask home"),
            ("result", "direct result home"),
        ] {
            let mut cg = maskmov_no_free_ymm_homes();
            let errors: crate::backend::CodegenErrors = Default::default();
            cg.state.codegen_errors = Some(errors.clone());
            match missing {
                "outer" => {
                    let _ = cg.state.value_locations.remove(&0);
                }
                "inner" => {
                    let _ = cg.state.value_locations.remove(&1);
                }
                "result" => {
                    cg.reg_assignments.remove(&2);
                    cg.reg_assignments.insert(107, PhysReg(25)); // keep ymm7 occupied
                    let _ = cg.state.value_locations.remove(&2);
                }
                _ => unreachable!(),
            }

            cg.emit_avx_sel_maskload3(
                &IntrinsicOp::SelMaskLoad3Ps256,
                &Some(Value(2)),
                &[
                    Operand::Value(Value(0)),
                    Operand::Value(Value(1)),
                    Operand::Value(Value(3)),
                    Operand::Value(Value(3)),
                    Operand::Value(Value(3)),
                    imm(0),
                ],
            );

            assert!(
                cg.state.out.buf.is_empty(),
                "{missing}: {}",
                cg.state.out.buf
            );
            let message = errors
                .lock()
                .unwrap()
                .iter()
                .next()
                .map(|(_, _, _, message)| message.clone())
                .expect("invalid homes are reported to the codegen error sink");
            assert!(message.contains(expected), "{message}");
        }
    }

    /// Routing pin: the map-specific 3-way fused family must reach its
    /// dedicated maskmov emitter, not the generic SIMD fallback.
    #[test]
    fn emit_intrinsic_impl_routes_nested_select_maskload_fusion() {
        let mut cg = maskmov_homes();
        cg.avx2_enabled = true;
        cg.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::SelMaskLoad3Ps256,
            &None,
            &[
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                Operand::Value(Value(3)),
                imm(0),
            ],
        );
        assert_eq!(
            cg.state.out.buf.matches("vmaskmovps (%rdi)").count(),
            3,
            "{}",
            cg.state.out.buf
        );
    }

    /// VCVTPH2PS reads four halves from the low 64 bits of an XMM source and
    /// writes eight floats. A register source is therefore named at XMM width;
    /// `%ymm6, %ymm7` is the operand-size mismatch the assembler rejects.
    #[test]
    fn widening_convert_reads_a_register_source_at_xmm_width() {
        let mut cg = register_homes();
        cg.emit_avx_fp_256_op(
            &Value(2),
            &IntrinsicOp::CvtPh2Ps256,
            &[Operand::Value(Value(0))],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vcvtph2ps %xmm6, %ymm7"), "{out}");
        assert!(!out.contains("%ymm6, %ymm7"), "{out}");
    }

    /// A stack-homed source is a 16-byte home. The memory operand is one
    /// `vcvtph2ps` with no separate load, and the result is a YMM store.
    #[test]
    fn widening_convert_folds_a_16_byte_memory_source() {
        let mut cg = X86Codegen::new();
        // Source id 5 lives at -192(%rbp); destination id 2 at -96(%rbp).
        for (id, off) in [(5u32, -192i64), (2, -96)] {
            cg.state.value_locations.insert(id, StackSlot(off));
            cg.state.vector_values.insert(id);
        }
        cg.state.value_use_counts = vec![1; 10];
        cg.emit_avx_fp_256_op(
            &Value(2),
            &IntrinsicOp::CvtPh2Ps256,
            &[Operand::Value(Value(5))],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vcvtph2ps -192(%rbp), %ymm0"), "{out}");
        assert!(
            !out.contains("vmovdqu %xmm"),
            "a 16-byte load must not be emitted: {out}"
        );
    }

    /// VCVTPS2PH takes a YMM source (register only; memory is its destination)
    /// and writes an XMM result, with the rounding control as an imm8.
    #[test]
    fn narrowing_convert_reads_ymm_writes_xmm_and_keeps_the_immediate() {
        let mut cg = register_homes();
        cg.emit_avx_fp_256_op(
            &Value(2),
            &IntrinsicOp::CvtPs2Ph256,
            &[Operand::Value(Value(0)), imm(4)],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vcvtps2ph $4, %ymm6, %xmm7"), "{out}");
    }

    /// The 128-bit forms are VEX-only. Emitting them through the legacy SSE
    /// closure would produce a non-VEX `cvtph2ps`, which does not exist.
    #[test]
    fn f16c_128_forms_are_vex_and_carry_their_immediate() {
        let mut cg = register_homes();
        cg.emit_f16c_128(
            &Value(2),
            &IntrinsicOp::CvtPh2Ps128,
            &[Operand::Value(Value(0))],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vcvtph2ps %xmm6, %xmm7"), "{out}");

        let mut cg = register_homes();
        cg.emit_f16c_128(
            &Value(2),
            &IntrinsicOp::CvtPs2Ph128,
            &[Operand::Value(Value(0)), imm(255)],
        );
        let out = &cg.state.out.buf;
        assert!(out.contains("vcvtps2ph $255, %xmm6, %xmm7"), "{out}");
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("cvt")),
            "every F16C instruction must be VEX-encoded: {out}"
        );
    }

    /// The dispatcher must route the 128-bit F16C ops to their VEX emitter.
    /// If they fell through, the op would be silently dropped or emitted as
    /// its legacy-SSE spelling.
    #[test]
    fn emit_simd_op_routes_128_bit_f16c_to_the_vex_emitter() {
        let mut cg = register_homes();
        let handled = cg.emit_simd_op(
            &Some(Value(2)),
            &IntrinsicOp::CvtPh2Ps128,
            &Some(Value(2)),
            &[Operand::Value(Value(0))],
        );
        assert!(handled, "CvtPh2Ps128 must be handled by emit_simd_op");
        assert!(cg.state.out.buf.contains("vcvtph2ps %xmm6, %xmm7"));
    }

    /// The value-result `movss` / `movsd` merge is emitted as the three-operand
    /// VEX form under AVX, and as the two-operand legacy form without it. A
    /// legacy instruction while the upper YMM state may be dirty costs a
    /// transition penalty on pre-Skylake cores, so the VEX form is required
    /// whenever AVX is on. Lines are compared exactly: the legacy text is a
    /// substring of the VEX text.
    #[test]
    fn movs_merge_uses_vex_three_operand_form_under_avx() {
        let lines = |cg: &X86Codegen| -> Vec<String> {
            cg.state
                .out
                .buf
                .lines()
                .map(|l| l.trim().to_string())
                .collect()
        };
        let args = [Operand::Value(Value(0)), Operand::Value(Value(1))];

        let mut avx = register_homes();
        avx.avx_enabled = true;
        let handled = avx.emit_simd_op(&Some(Value(2)), &IntrinsicOp::Movss128, &None, &args);
        assert!(handled, "value-result Movss128 must be handled");
        let out = lines(&avx);
        assert!(
            out.iter().any(|l| l == "vmovss %xmm1, %xmm0, %xmm0"),
            "{out:?}"
        );
        assert!(
            !out.iter().any(|l| l == "movss %xmm1, %xmm0"),
            "legacy SSE under AVX: {out:?}"
        );

        let mut legacy = register_homes();
        legacy.avx_enabled = false;
        assert!(legacy.emit_simd_op(&Some(Value(2)), &IntrinsicOp::Movss128, &None, &args));
        let out = lines(&legacy);
        assert!(out.iter().any(|l| l == "movss %xmm1, %xmm0"), "{out:?}");
        assert!(
            !out.iter().any(|l| l.starts_with('v')),
            "VEX without AVX: {out:?}"
        );

        let mut dbl = register_homes();
        dbl.avx_enabled = true;
        assert!(dbl.emit_simd_op(&Some(Value(2)), &IntrinsicOp::Movsd128, &None, &args));
        assert!(
            lines(&dbl)
                .iter()
                .any(|l| l == "vmovsd %xmm1, %xmm0, %xmm0")
        );
    }

    /// The memory-result form now shares the helper, so it gets the same VEX
    /// rule. Before this change it used a legacy `movss` whenever AVX2 was on.
    #[test]
    fn movs_merge_memory_result_form_is_vex_under_avx2() {
        let mut cg = register_homes();
        cg.avx_enabled = true;
        cg.avx2_enabled = true;
        let args = [Operand::Value(Value(0)), Operand::Value(Value(1))];
        assert!(cg.emit_simd_op(&None, &IntrinsicOp::Movss128, &Some(Value(2)), &args));
        let out = cg
            .state
            .out
            .buf
            .lines()
            .map(|l| l.trim().to_string())
            .collect::<Vec<_>>();
        assert!(
            out.iter().any(|l| l == "vmovss %xmm1, %xmm0, %xmm0"),
            "{out:?}"
        );
        assert!(!out.iter().any(|l| l == "movss %xmm1, %xmm0"), "{out:?}");
    }

    /// The F32x4 broadcast uses the one-uop register form under AVX2, which the
    /// peephole can fold with a feeding load. Plain AVX keeps `shufps`, because
    /// VBROADCASTSS with a register source is an AVX2 encoding.
    #[test]
    fn f32x4_broadcast_uses_vbroadcastss_only_under_avx2() {
        let args = [Operand::Value(Value(0))];
        let mut avx2 = register_homes();
        avx2.avx_enabled = true;
        avx2.avx2_enabled = true;
        avx2.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::VecBroadcastF32x4,
            &None,
            &args,
        );
        let out = avx2
            .state
            .out
            .buf
            .lines()
            .map(|l| l.trim().to_string())
            .collect::<Vec<_>>();
        assert!(
            out.iter().any(|l| l == "vbroadcastss %xmm0, %xmm0"),
            "{out:?}"
        );
        assert!(!out.iter().any(|l| l.contains("shufps")), "{out:?}");

        let mut avx = register_homes();
        avx.avx_enabled = true;
        avx.avx2_enabled = false;
        avx.emit_intrinsic_impl(
            &Some(Value(2)),
            &IntrinsicOp::VecBroadcastF32x4,
            &None,
            &args,
        );
        let out = avx
            .state
            .out
            .buf
            .lines()
            .map(|l| l.trim().to_string())
            .collect::<Vec<_>>();
        assert!(!out.iter().any(|l| l.contains("vbroadcastss")), "{out:?}");
    }

    /// The 256-bit F16C ops take the register-result path like their siblings
    /// (`CvtPd2Ps256` narrows the same way). The 128-bit ones do not: they keep
    /// the memory-result form, which is the existing 128-bit convert behaviour.
    #[test]
    fn f16c_256_ops_are_on_the_register_result_path() {
        assert!(X86Codegen::is_avx_fp_256_op(&IntrinsicOp::CvtPh2Ps256));
        assert!(X86Codegen::is_avx_fp_256_op(&IntrinsicOp::CvtPs2Ph256));
        assert!(!X86Codegen::is_avx_fp_256_op(&IntrinsicOp::CvtPh2Ps128));
        assert!(!X86Codegen::is_avx_fp_256_op(&IntrinsicOp::CvtPs2Ph128));
    }

    /// Emitted lines of one `emit_simd_op` call, trimmed.
    fn emitted_lines(cg: &X86Codegen) -> Vec<String> {
        cg.state
            .out
            .buf
            .lines()
            .map(|l| l.trim().to_string())
            .collect()
    }

    /// `{x, 0, 0, 0}` under AVX: a zero idiom and one three-operand `vmovss`
    /// merge, with nothing broadcast and nothing spilled to the stack.
    #[test]
    fn set_lane0_under_avx_is_a_zero_idiom_and_one_merge() {
        let mut cg = register_homes();
        cg.avx_enabled = true;
        let args = [Operand::Value(Value(0))];
        assert!(cg.emit_simd_op(&Some(Value(2)), &IntrinsicOp::SetLane0F32x4, &None, &args));
        let out = emitted_lines(&cg);
        assert!(
            out.iter().any(|l| l == "vxorps %xmm1, %xmm1, %xmm1"),
            "{out:?}"
        );
        assert!(
            out.iter().any(|l| l == "vmovss %xmm0, %xmm1, %xmm1"),
            "{out:?}"
        );
        for bad in ["vshufps", "vbroadcastss", "shufps", "(%rsp)"] {
            assert!(!out.iter().any(|l| l.contains(bad)), "{bad} in {out:?}");
        }
    }

    /// Without AVX the same value uses the two-operand legacy form, and the
    /// merge is into %xmm1 so the zeroed upper lanes are the destination's own.
    #[test]
    fn set_lane0_without_avx_is_the_legacy_two_operand_form() {
        let mut cg = register_homes();
        cg.avx_enabled = false;
        let args = [Operand::Value(Value(0))];
        assert!(cg.emit_simd_op(&Some(Value(2)), &IntrinsicOp::SetLane0F32x4, &None, &args));
        let out = emitted_lines(&cg);
        assert!(out.iter().any(|l| l == "xorps %xmm1, %xmm1"), "{out:?}");
        assert!(out.iter().any(|l| l == "movss %xmm0, %xmm1"), "{out:?}");
        assert!(
            !out.iter().any(|l| l.starts_with('v')),
            "VEX under no-AVX: {out:?}"
        );
    }

    /// A dead result has no home, so the op is handled and emits nothing.
    #[test]
    fn set_lane0_with_a_dead_result_emits_nothing() {
        let mut cg = register_homes();
        cg.avx_enabled = true;
        let args = [Operand::Value(Value(0))];
        assert!(cg.emit_simd_op(&None, &IntrinsicOp::SetLane0F32x4, &None, &args));
        assert!(cg.state.out.buf.is_empty(), "{:?}", cg.state.out.buf);
    }
}
