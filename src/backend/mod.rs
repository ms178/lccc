pub(crate) mod asm_expr; // Shared assembly expression evaluator (arithmetic, bitwise, parens)
pub(crate) mod asm_preprocess; // Shared GAS preprocessing: comments, macros, rept, conditionals
pub(crate) mod common;
#[expect(dead_code)] // Defines ELF standard constants/helpers; not all used by every backend
pub(crate) mod elf;
pub(crate) mod elf_writer_common; // Shared x86/i686 assembler ELF writer
#[cfg_attr(feature = "gcc_linker", allow(dead_code))]
// Built-in linker code unused when gcc handles linking
pub mod linker_common;
pub(crate) mod metric_pair; // Dual-layout metric peephole pair scheduling (all backends)
pub(crate) mod peephole_common; // Shared peephole optimizer utilities (word matching, LineStore)

// Shared codegen framework, split into focused modules:
pub(crate) mod call_abi; // Unified ABI classification: call args + callee params, stack computation
pub(crate) mod cast; // Cast and float operation classification
pub(crate) mod cfi_lower; // Shared .cfi_* -> .eh_frame lowering (x86, i686, AArch64, RISC-V)
pub(crate) mod cfi_synth; // Unwind info derived from final x86/i686 code
pub(crate) mod f128_softfloat; // Shared F128 soft-float orchestration (ARM + RISC-V)
pub(crate) mod generation; // Module/function/instruction dispatch
mod global_alignment;
pub(crate) mod inline_asm; // InlineAsmEmitter trait and shared framework
mod label_identity;
pub(crate) mod stack_layout; // Stack layout: slot assignment, alloca coalescing, regalloc helpers
pub mod stack_protector; // -fstack-protector* IR instrumentation & -mstack-protector-guard*
pub(crate) mod state; // CodegenState, StackSlot, SlotAddr
pub(crate) mod traits; // ArchCodegen trait with default implementations
pub(crate) mod x86_common; // Shared x86/i686 register names, condition codes, asm template parsing
pub(crate) mod x86_late_text; // -mharden-sls=, -mcld, notrack jump tables: rules on the finished x86 text
pub(crate) mod x86_vzeroupper; // where `vzeroupper` stands: a dataflow over the text of each x86 function
pub(crate) mod x86_zmm_homes; // 512-bit vector objects that live in zmm16..zmm31 instead of a stack slot
pub mod zero_call_used_regs; // -fzero-call-used-regs=* post-peephole return-site zeroing

// Register allocation and liveness analysis
pub(crate) mod live_range; // Linear scan data structures (LiveRange, LinearScanAllocator)
pub(crate) mod liveness; // Live interval computation
pub(crate) mod local_escape; // Whether the address of a local stack object leaves its accesses
pub(crate) mod location_alloc;
pub(crate) mod narrow_copy; // Bounded aggregate tail copy, shared by both x86 backends
pub(crate) mod regalloc; // Linear scan register allocator
pub(crate) mod ret_dup; // Return duplication into call blocks (sibling calls in branch arms)
pub(crate) mod split_ranges; // Live range splitting for call-spanning values // P0-A global location allocation (cross-block GLA)

pub(crate) mod arm;
pub(crate) mod i686;
pub(crate) mod riscv;
pub mod x86;

use crate::backend::state::FnEntryRows;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::ir::reexports::{IrModule, TlsModel};
use std::fmt::Write as _;

/// Function-entry mcount instrumentation, derived from `-pg` (and its `-m`
/// sub-mode flags).
///
/// GCC's mcount flag family is implemented at the codegen level by emitting a
/// single 5-byte instruction (a `call` or a NOP) at function entry, optionally
/// recorded in `__mcount_loc` for the runtime patcher. Measured GCC 14.2
/// reference shapes:
///
/// - `-pg` alone: frame is set up FIRST (`push %rbp; mov %rsp,%rbp`), then
///   `call mcount` — the classic mcount ABI reads the parent PC through the
///   frame. GCC rejects `-pg` together with `-fomit-frame-pointer`.
/// - `-pg -mfentry`: `call __fentry__` is the very FIRST instruction (before
///   any prologue save) — the kernel x86_64 default.
/// - `-pg -mrecord-mcount`: also emit a pointer-sized entry in a
///   `__mcount_loc,"a",@progbits` section pointing at each call site
///   (`CONFIG_FTRACE_MCOUNT_USE_CC=y`; no post-link recordmcount step).
/// - `-pg -mnop-mcount`: replace the call with the kernel's canonical 5-byte
///   NOP (`0f 1f 44 00 00`); the location is still recorded when `record` is
///   also set. With `CONFIG_HAVE_OBJTOOL_NOP_MCOUNT` objtool converts the
///   recorded sites at link time.
///
/// Contract: `-pg` is the trigger; the `-m` sub-mode flags are inert without
/// it. The kernel relies on this — `CFLAGS_REMOVE_xxx = -pg` (e.g. for VDSO
/// objects) leaves `-mfentry`/`-mrecord-mcount` in CFLAGS expecting no-ops.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct McountInstrumentation {
    /// `-mfentry`: emit `call __fentry__` instead of `call mcount`.
    pub use_fentry: bool,
    /// `-mrecord-mcount`: record each call site in `__mcount_loc`.
    pub record: bool,
    /// `-mnop-mcount`: emit a 5-byte NOP instead of a call. The location is
    /// still recorded in `__mcount_loc` when `record` is also set.
    pub nop: bool,
    /// `-mfentry-name=NAME`: the function called in place of `__fentry__`.
    /// Measured on GCC 16.2: `call NAME`, and only where `-mfentry` is in
    /// force (`-pg -mno-fentry -mfentry-name=foo` still calls `mcount`).
    pub fentry_name: Option<&'static str>,
    /// `-mfentry-section=NAME`: the section of the `-mrecord-mcount`
    /// records in place of `__mcount_loc`. Without `-mrecord-mcount` there
    /// are no records and the name is not used (GCC 16.2, measured).
    pub record_section: Option<&'static str>,
}

impl McountInstrumentation {
    /// The function a `-mfentry` site calls.
    pub(crate) fn fentry_symbol(&self) -> &'static str {
        self.fentry_name.unwrap_or("__fentry__")
    }

    /// The section the call sites are recorded in.
    pub(crate) fn record_section_name(&self) -> &'static str {
        self.record_section.unwrap_or("__mcount_loc")
    }
}

/// Invocation-local observations: later shipped IPA retries replace earlier
/// observations; exploratory layout emissions never enter this report.
pub(crate) type FrameReport = std::sync::Arc<
    std::sync::Mutex<std::collections::BTreeMap<String, (crate::common::source::Span, u64)>>,
>;

/// Codegen-proven debug homes for one invocation. Parameters are keyed by
/// (function, original C parameter index); locals by (function, alloca Value
/// id). One lock gives the driver a consistent view and avoids per-map lock
/// traffic on every shipped function. Later IPA retries replace earlier
/// observations; exploratory emissions never enter the report.
#[derive(Debug, Default)]
pub(crate) struct DebugHomeReport {
    pub parameters: std::collections::BTreeMap<(String, usize), DebugHome>,
    pub locals: std::collections::BTreeMap<(String, u32), DebugHome>,
}

pub(crate) type DebugHomes = std::sync::Arc<std::sync::Mutex<DebugHomeReport>>;

/// What code generation has to refuse: errors only it can see, with the
/// place GCC reports them at. The driver prints them and fails the
/// compilation. An ordered set, because the x86-64 pipeline generates a
/// function more than once (interprocedural register allocation retries)
/// and every round finds the same error.
pub(crate) type CodegenErrors =
    std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<(u32, u32, u32, String)>>>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct DebugHome {
    pub base_register: u8,
    pub offset: i64,
}

/// Options that control code generation, parsed from CLI flags.
#[derive(Debug, Clone, Default)]
pub(crate) struct CodegenOptions {
    pub(crate) frame_report: Option<FrameReport>,
    /// Where code generation reports what it refuses (`CodegenErrors`).
    pub(crate) codegen_errors: Option<CodegenErrors>,
    pub(crate) debug_homes: Option<DebugHomes>,
    /// Invocation-owned RA/codegen policy, parsed once by the driver before
    /// any per-function backend work starts.
    pub(crate) ra_config: std::sync::Arc<regalloc::RaConfig>,
    /// Disable register allocation for non-SSA `-O0` IR. Phi elimination can
    /// create multi-def values that the production scan must not coalesce.
    pub(crate) disable_regalloc: bool,
    /// Whether to generate fully interposable position-independent code
    /// (`-fPIC`/`-fpic`, or a shared object).
    pub(crate) pic: bool,
    /// Whether to generate position-independent executable code (`-fPIE`/
    /// `-fpie`). Unlike full PIC, ordinary data definitions in the executable
    /// are non-preemptible and may use direct RIP-relative references.
    pub(crate) pie: bool,
    /// `-fno-plt`: call external/interposable functions indirectly through the
    /// GOT (`call *sym@GOTPCREL(%rip)` on x86-64, `call *sym@GOT[(%ebx)]` on
    /// i686) instead of emitting PLT stubs.
    pub(crate) no_plt: bool,
    /// Whether the output is a SHARED OBJECT (`-shared`). Kept separate from
    /// `pic` on purpose: Local-Exec TLS (`%fs:sym@TPOFF`) is a link-time
    /// constant in every executable, PIE included, but the linker rejects
    /// `R_X86_64_TPOFF32` when producing a shared object. Codegen needs to
    /// tell those two apart; `pic` alone cannot.
    pub(crate) shared_lib: bool,
    /// The driver confirmed this translation unit is being linked IN THIS
    /// INVOCATION into a position-fixed ET_EXEC (no `-shared`, no `-r`, no
    /// `-pie`). Codegen may then use references that a linker can only
    /// resolve in position-fixed output — notably the SIB-scale-8 switch
    /// dispatch `jmp *tbl(,%rax,8)` with `R_X86_64_32S` plus `.quad` table
    /// entries: one instruction per dispatch instead of the portable
    /// table-base-load + entry-load sequence. Without this the driver has
    /// to assume the object may later be linked into an ET_DYN, where the
    /// linker rejects `R_X86_64_32S` ("recompile with -fPIC").
    pub(crate) fixed_exec_link: bool,
    /// `-ftls-model=` floor (GCC `flag_tls_default`). Together with `pic`
    /// (GCC's `flag_shlib`) it is the compilation-wide input of
    /// `common::tls::select_model`.
    pub(crate) tls_model_floor: Option<crate::common::tls::TlsModel>,
    /// Whether a return is `jmp __x86_return_thunk` (-mfunction-return=thunk-extern,
    /// thunk, thunk-inline; the last two say in `thunks` where the thunk is).
    pub(crate) function_return_thunk: bool,
    /// Whether an indirect call or jump goes through `__x86_indirect_thunk_REG`
    /// (-mindirect-branch=thunk-extern, thunk; the second defines them, `thunks`).
    pub(crate) indirect_branch_thunk: bool,
    /// Where the thunks are that the two options above name, and the CS prefix
    /// in front of a call to one (`x86_late_text`).
    pub(crate) thunks: x86_late_text::Thunks,
    /// Whether to expand the full retpoline inline at each indirect branch
    /// site (-mindirect-branch=thunk-inline). Kernel vDSO objects use this:
    /// they run in userspace and cannot reference kernel thunk symbols.
    pub(crate) indirect_branch_thunk_inline: bool,
    /// Patchable function entry: (total_nops, nops_before_entry).
    /// -fpatchable-function-entry=N[,M] emits NOP padding around function entry points
    /// and records them in __patchable_function_entries for runtime patching (ftrace).
    pub(crate) patchable_function_entry: Option<(u32, u32)>,
    /// Function-entry mcount instrumentation: -pg / -mfentry / -mrecord-mcount /
    /// -mnop-mcount. See `McountInstrumentation` for the measured GCC contract.
    pub(crate) mcount: Option<McountInstrumentation>,
    /// Whether to emit endbr64 at function entry points (-fcf-protection=branch).
    /// Required for Intel CET/IBT (Indirect Branch Tracking).
    pub(crate) cf_protection_branch: bool,
    /// `-mharden-sls=`: an `int3` behind returns and indirect jumps
    /// (`x86_late_text`).
    pub(crate) harden_sls: x86_late_text::HardenSls,
    /// `-mcld`: `cld` in front of every string instruction the compiler
    /// writes (`x86_late_text`).
    pub(crate) cld: bool,
    /// `-mno-vzeroupper`: no `vzeroupper` is placed where control leaves a
    /// function with the upper halves of the vector registers in use
    /// (`x86_vzeroupper`).  The ones a program writes stay.
    pub(crate) no_vzeroupper: bool,
    /// `-fstack-clash-protection`: probe every 4096-byte page of static and
    /// dynamic stack allocations so a frame cannot jump across a guard page.
    pub(crate) stack_clash_protection: bool,
    /// Resolved target stack-protector guard configuration (`-mstack-protector-guard*`).
    pub(crate) stack_protector_guard: Option<stack_protector::EffectiveStackGuard>,
    /// Byte alignment for function entry labels (`.p2align log2`). 0 = none.
    /// GCC/Clang use 16 at -O1..-O3 and none at -Os/-Oz.
    pub(crate) function_alignment: u32,
    /// Hard floor from -fmin-function-alignment=, including cold/size/attributed functions.
    pub(crate) min_function_alignment: u32,
    /// -mskip-rax-setup: omit the `xorl %eax,%eax` / `movb $n,%al` reporting the
    /// number of live SSE argument registers to a variadic callee. Only honoured
    /// together with `no_sse`, where no such register can be in use.
    pub(crate) skip_rax_setup: bool,
    /// The xmm register file is off-limits for compiler-chosen code
    /// (`-mno-sse`, `-mno-sse2`, and on i686 every invocation whose resolved
    /// ISA lacks SSE, e.g. a pre-SSE `-march=`). x86-64 keeps variadic
    /// prologues and `va_arg` off xmm and the driver fails closed on any
    /// remaining SSE reference; i686 drops its `movups` block copies.
    pub(crate) no_sse: bool,
    /// i686 only: SSE2 is not part of the resolved ISA (`-mno-sse2`,
    /// `-mno-sse`, `-mgeneral-regs-only`, or an `-march=` below SSE2). Scalar
    /// F32 arithmetic, compares and int<->F32 casts then use x87 instead of
    /// the SSE2 `movd`-based forms. `false` (the derived default) is the
    /// GCC 16.2 `-m32` baseline, `-march=x86-64`.
    pub(crate) i686_no_sse2: bool,
    /// i686 only: SSE3 is not part of the resolved ISA, so FISTTP is
    /// unavailable and truncating float->int conversions switch the x87
    /// rounding control instead. The driver sets this for the default `-m32`
    /// baseline (x86-64-v1 has no SSE3).
    pub(crate) i686_no_sse3: bool,
    /// Whether to use only general-purpose registers (-mgeneral-regs-only).
    /// On AArch64, this prevents FP/SIMD register usage in variadic function
    /// prologues (no q0-q7 saves) and sets __vr_offs=0 in va_start.
    /// The Linux kernel uses this to avoid touching NEON/FP state.
    /// TODO: Full -mgeneral-regs-only support would also need to avoid NEON/FP in
    /// popcount, byte-swap, float casts, and other FP codegen paths. Currently only
    /// the variadic ABI path is gated, which is sufficient for the Linux kernel
    /// (kernel code doesn't use floats or popcount builtins in hot paths).
    pub(crate) general_regs_only: bool,
    /// Whether to use the kernel code model (-mcmodel=kernel). All symbols
    /// are assumed to be in the negative 2GB of the virtual address space.
    /// Uses absolute sign-extended 32-bit addressing (movq $symbol) for
    /// global address references, producing R_X86_64_32S relocations.
    pub(crate) code_model_kernel: bool,
    /// Whether to disable jump table emission for switch statements (-fno-jump-tables).
    /// When true, all switch statements use compare-and-branch chains instead of
    /// indirect jumps through a jump table. Required by the Linux kernel when building
    /// with retpoline (-mindirect-branch=thunk-extern) to avoid indirect jumps that
    /// objtool would reject.
    pub(crate) no_jump_tables: bool,
    /// Whether the target has BMI2 (`-mbmi2` or an enabling `-march`).
    /// Gates SHLX/SHRX/SARX selection for variable shifts.
    pub(crate) bmi2: bool,
    /// Whether the target has APX Foundation (`-mapx` / `-mapxf`).
    /// Gates extra GPRs `%r16`–`%r31` and NDD 3-operand integer ALU.
    /// Must stay off unless the TU asked for it: those encodings are #UD
    /// on every shipping Intel/AMD core as of 2026 (Raptor Lake, Zen 5, …).
    pub(crate) apx: bool,
    /// Measured microarchitectural tuning row selected by `-mtune`/`-march`
    /// (see `backend::x86::cpu_model`).  Drives every decision that depends
    /// on instruction latency/µop facts rather than ISA availability.
    pub(crate) tune: crate::backend::x86::cpu_model::X86Tune,
    /// Whether the target has BMI1 (`-mbmi` or an enabling `-march`).
    /// Gates scalar ANDN selection; emitting it without this contract would
    /// introduce SIGILL on baseline x86-64.
    pub(crate) bmi1: bool,
    /// Whether the target has LZCNT (`-mlzcnt`, ABM, or an enabling
    /// `-march` such as x86-64-v3). LZCNT/TZCNT are NOT baseline x86-64:
    /// on CPUs without the feature the F3-prefixed encodings (F3 0F BD/BC)
    /// decode as BSR/BSF and silently return the bit INDEX instead of a
    /// zero COUNT — no #UD, just wrong data (observed as the preboot ZSTD
    /// decoder's "corruption detected" when an lccc-built kernel boots on
    /// QEMU's default qemu64 TCG CPU). Gates the Clz/Ctz lowering; the
    /// fallback is BSR/BSF plus an explicit zero fixup so the IR's defined
    /// Clz(0)/Ctz(0) == width semantics (matching constant folding) hold.
    pub(crate) lzcnt: bool,
    /// Whether the target has POPCNT (`-mpopcnt` or an enabling `-march`
    /// such as x86-64-v2/Nehalem). 0F B8 is #UD on pre-Nehalem x86-64.
    /// Gates the Popcount lowering; the fallback is an shr/adc bit loop
    /// in %rax/%rcx.
    pub(crate) popcnt: bool,
    /// `CCC_NO_PREFETCH`: drop every `__builtin_prefetch` hint. A pure
    /// performance bisection switch (prefetching has no semantic content),
    /// read once by the driver so every backend honours the same decision
    /// and an arm built with it is byte-comparable against one without.
    pub(crate) no_prefetch: bool,
    /// x86/i686 prefetch forms the target may use (see
    /// `x86_common::prefetch_mnemonic`). The x86-64 backend forces `sse`
    /// on: the SSE prefetch family is x86-64 baseline.
    pub(crate) x86_prefetch: x86_common::X86PrefetchIsa,
    /// Whether the target has AVX-512F (from -mavx512f / -march=*avx512*).
    /// Enables the 1-uop EVEX GPR-source vpbroadcast for scalar->vector splats.
    pub(crate) avx512: bool,
    /// AVX-512BW (k-register 8/16-bit integer forms: `kmovw`, `knotw`,
    /// `kaddw` …). Required before a `kmovw` may stand for a 16-bit operand;
    /// without it the width has to be carried in a `kmovd`.
    pub(crate) avx512bw: bool,
    /// AVX-512DQ (k-register byte forms: `kmovb`, `knotb`, `kaddb`,
    /// `kmovq`'s GPR-to-k register form …). AVX512F alone has no byte or
    /// 64-bit-integer mask forms.
    pub(crate) avx512dq: bool,
    /// Whether the target has AVX-512VL *together with* AVX-512F (GCC
    /// semantics: `-mavx512vl` alone implies the F base).  Gates the
    /// 128/256-bit EVEX forms — e.g. xmm `vprold`, which is #UD with F
    /// alone (EVEX.L'L=00 requires VL).  Drives the single-uop integer
    /// vector rotate selection in the ARX lowering.
    pub(crate) avx512vl: bool,
    /// x86-64 code-generation ISA permission (single source of truth for
    /// every VEX / SSE4.1 / FMA3 / ymm emission decision in the backend; see
    /// `x86::isa`).  `NONE` on non-x86-64 targets.
    pub(crate) isa: x86::isa::X86Isa,
    /// AVX2 (ymm integer) permission for the i686 backend, which carries no
    /// `isa` (its `x86_isa()` is NONE). Keys the AVX1-legal fallbacks of the
    /// 256-bit splat and extract families. `false` on every other target.
    pub(crate) i686_avx2: bool,
    /// SSE4.1 permission for the i686 backend, which carries no `isa`.
    /// Gates the single-instruction forms that SSE4.1 introduced and that the
    /// SSE2 sequences emulate at several times the cost -- `pmulld` for a
    /// four-lane int32 product (SSE2 needs two `pmuludq` plus four shuffles),
    /// `ptest`, `pminsd/pmaxsd`, `roundps`. `x86_isa()` is NONE on i686, so
    /// without this flag the emulations are the only reachable path even
    /// under `-mavx512f`. `false` on every other target.
    pub(crate) i686_sse41: bool,
    /// AVX (VEX.128) permission for the i686 backend. The 128-bit VEX forms
    /// (e.g. `vmovntdqa %xmm`) are AVX1-legal, so they key on this flag rather
    /// than on `isa`, which is NONE on i686. `false` on every other target.
    pub(crate) i686_avx: bool,
    /// Whether to suppress linker relaxation (-mno-relax, RISC-V only).
    /// When true, the codegen emits `.option norelax` at the top of the
    /// assembly output, which prevents the GNU assembler from generating
    /// R_RISCV_RELAX relocation entries. This is required for the Linux
    /// kernel's EFI stub, which uses -fpic -mno-relax to ensure no
    /// absolute symbol references are introduced by linker relaxation.
    pub(crate) no_relax: bool,
    /// Whether to emit debug info (.file/.loc directives) when compiling with -g.
    /// When true, the codegen emits DWARF line number directives based on
    /// source_spans attached to each IR instruction during lowering.
    pub(crate) debug_info: bool,
    /// Whether to place each function in its own ELF section (-ffunction-sections).
    /// When true, each function is emitted into `.text.funcname` instead of `.text`.
    /// This enables the linker's `--gc-sections` to discard unreferenced functions.
    pub(crate) function_sections: bool,
    /// Whether to place each data object in its own ELF section (-fdata-sections).
    /// When true, each global variable is emitted into its own section
    /// (e.g., `.data.varname`, `.rodata.varname`, `.bss.varname`).
    /// This enables the linker's `--gc-sections` to discard unreferenced data.
    pub(crate) data_sections: bool,
    /// Whether to prepend `.code16gcc` to the assembly output (-m16).
    /// When true, the GNU assembler treats the 32-bit instructions as code
    /// that will run in 16-bit real mode, adding operand/address-size override
    /// prefixes as needed. Used by the Linux kernel boot code.
    pub(crate) code16gcc: bool,
    /// Number of integer arguments passed in registers (i686 only, -mregparm=N).
    /// 0 = standard cdecl (all args on stack), 1-3 = pass first N integer args
    /// in EAX, EDX, ECX respectively. Used by the Linux kernel boot code
    /// (-mregparm=3) to reduce code size in 16-bit real mode.
    pub(crate) regparm: u8,
    /// Requested stack boundary in bytes (16 = SysV default). i686 honours
    /// 4/8 to shrink frames in kernel realmode code; x86-64 ignores <16.
    pub(crate) preferred_stack_bytes: u8,
    /// Permit fused multiply-add contraction in BACKEND fusion (scalar
    /// vfmadd231s{s,d} on x86, fmadd on AArch64). The vectorizer receives the
    /// same contract via run_passes; both consumers must agree or
    /// -ffp-contract=off silently loses its single-rounding guarantee in
    /// whichever layer was forgotten.
    pub(crate) fp_contract: crate::common::fp_contract::FpContract,
    /// Whether the x86 target has FMA3 (`-mfma` or an enabling `-march` such
    /// as x86-64-v3). Scalar FMA fusion (`vfmadd231s{s,d}`) is contraction
    /// *and* an ISA feature: GCC only emits it when both are present, and
    /// emitting FMA3 on a baseline (SSE2) target is SIGILL on pre-Haswell
    /// hardware. AArch64 needs no such gate (`fmadd` is baseline ISA there);
    /// i686/RISC-V never emit fused FP mul-add.
    pub(crate) fma: bool,
    /// Whether to omit the frame pointer (-fomit-frame-pointer).
    /// When true, functions do not set up EBP as a frame pointer, freeing it
    /// as a general register and saving prologue/epilogue instructions.
    /// Used by the Linux kernel boot code to reduce code size.
    pub(crate) omit_frame_pointer: bool,
    /// Whether to emit CFI directives (.cfi_startproc, .cfi_endproc, etc.)
    /// for generating .eh_frame unwind tables. Enabled by default (like GCC).
    /// Disabled by -fno-asynchronous-unwind-tables or -fno-unwind-tables.
    /// Many programs (LuaJIT, libunwind users) require .eh_frame for exception
    /// handling and stack unwinding.
    pub(crate) emit_cfi: bool,
    /// Whether to optimize for size (-Os/-Oz). When true, codegen prefers the
    /// shorter sequence over the faster one (e.g. `idiv` over a magic-number
    /// multiply for constant division, `imul` over a multi-instruction LEA
    /// chain). When false (-O1/-O2/-O3), codegen uses the fastest sequence
    /// even if it is a few bytes longer. Mirrors GCC/Clang's -Os behaviour.
    pub(crate) optimize_for_size: bool,
    /// `-fzero-call-used-regs=<mode>` default mode for functions in this TU.
    pub(crate) zero_call_used_regs: zero_call_used_regs::ZeroCallUsedRegs,
    /// Whether FP/SIMD caller-saved registers exist and may be touched by
    /// `-fzero-call-used-regs=` on this target/ISA invocation.
    pub(crate) zero_call_used_regs_fp_simd: bool,
}

/// Target architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    X86_64,
    I686,
    Aarch64,
    Riscv64,
}

/// Turn the codegen's bare function-boundary markers into their final form:
/// full CFI derived from the final code when unwind tables are on, nothing
/// when they are off.
fn finish_fn_boundaries(
    asm: &str,
    state: &state::CodegenState,
    emit_cfi: bool,
    arch: cfi_synth::CfiArch,
) -> String {
    let marked = &state.fn_boundary_marked;
    if marked.is_empty() {
        asm.to_string()
    } else if emit_cfi {
        let pops = cfi_synth::CalleePops {
            direct: &state.callee_pops_direct,
            indirect: &state.callee_pops_indirect,
        };
        cfi_synth::synthesize(asm, arch, marked, pops)
    } else {
        strip_fn_boundary_markers(asm, marked)
    }
}

/// Insert each function's `-g` entry rows (`CodegenState::fn_entry_locs`)
/// directly after its `NAME:` label, as GCC places `.loc` ahead of the
/// prologue. Runs after the peephole, zero-call-used-regs and CFI
/// finishing, whose entry matchers need the exact label/`.cfi_startproc`/
/// prologue shape -- a `.loc` inside it disabled dead-store elimination
/// and CFI synthesis. Only the first `NAME:` of each recorded function is
/// taken, so a same-named label in later top-level asm is left alone.
///
/// The declarator row comes first and carries `is_stmt 0`: it states where the
/// declaration starts (`DW_AT_decl_line`/`DW_AT_decl_column`) without claiming
/// to be a statement, so a debugger neither lists it nor stops on it.  The
/// body row that follows is the function's first statement row, at the same
/// address, exactly as gcc and clang start the line program at the opening
/// brace.
pub(crate) fn insert_fn_entry_locs(asm: String, locs: &FxHashMap<String, FnEntryRows>) -> String {
    if locs.is_empty() {
        return asm;
    }
    let mut pending: FxHashSet<&str> = locs.keys().map(String::as_str).collect();
    // The lines of the function being walked, so the prologue marker can be
    // repaired once its body is known (see `add_missing_prologue_end`).
    let mut body: Vec<String> = Vec::new();
    let mut out = String::with_capacity(asm.len() + locs.len() * 32);
    let flush = |body: &mut Vec<String>, out: &mut String| {
        add_missing_prologue_end(body);
        for line in body.drain(..) {
            out.push_str(&line);
        }
    };
    for line in asm.split_inclusive('\n') {
        let starts_function = line
            .trim()
            .strip_suffix(':')
            .is_some_and(|name| pending.contains(name));
        if starts_function {
            flush(&mut body, &mut out);
        }
        body.push(line.to_string());
        let Some(name) = line.trim().strip_suffix(':') else {
            continue;
        };
        if pending.remove(name) {
            let rows = locs[name];
            let (file, row, column) = rows.body;
            match rows.decl {
                Some((decl_file, decl_row, decl_column)) => {
                    body.push(format!(
                        ".loc {decl_file} {decl_row} {decl_column} is_stmt 0\n"
                    ));
                    // `is_stmt` is sticky in GAS (and in the assembler that reads
                    // this): without the explicit restore the declarator row
                    // above would turn every later row of the function into a
                    // non-statement, which is exactly what a debugger must not
                    // see.  A function with no declarator row never changes the
                    // flag, so its body row stays bare -- byte for byte what
                    // codegen would have written on its own.
                    body.push(format!(".loc {file} {row} {column} is_stmt 1\n"));
                }
                None => body.push(format!(".loc {file} {row} {column}\n")),
            }
        }
    }
    flush(&mut body, &mut out);
    out
}

/// Ensure the function in `body` states where its prologue ends.
///
/// Codegen marks the first row after the prologue, and the peephole holds a
/// `.loc` until the instruction it introduces survives: when that statement is
/// optimized away entirely (measured on i686: `int a = value;` folded into the
/// parameter store), the row -- and the marker with it -- is dropped, and the
/// function loses the one piece of information a debugger's prologue skip
/// needs.  The row that survives is still after the prologue, so the marker
/// belongs on the first row the function kept.  Nothing is moved when codegen's
/// marker survived: this only fills a hole, it never re-states a position.
fn add_missing_prologue_end(body: &mut [String]) {
    let rows: Vec<usize> = body
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            line.trim_start()
                .strip_prefix(".loc")
                .is_some_and(|rest| rest.starts_with([' ', '\t']))
        })
        .map(|(index, _)| index)
        .collect();
    // The first two rows are the function's entry rows (`NAME:` is directly
    // before them); a body without a third row has nothing to mark.
    let Some(&first) = rows.get(2) else {
        return;
    };
    if rows
        .iter()
        .any(|&index| body[index].contains(" prologue_end"))
    {
        return;
    }
    let line = &mut body[first];
    if let Some(stripped) = line.strip_suffix('\n') {
        *line = format!("{stripped} prologue_end\n");
    } else {
        line.push_str(" prologue_end");
    }
}

/// Remove the `.cfi_startproc`/`.cfi_endproc` function delimiters that the
/// x86-64/i686 codegen emits for its peephole when unwind tables are disabled
/// (`CodegenState::fn_boundary_markers`). With `emit_cfi` off no other CFI
/// directive is generated for these functions, so what remains is exactly
/// the no-unwind output.
///
/// Only the codegen's own markers go: the `.cfi_startproc` directly after
/// the `NAME:` label and the `.cfi_endproc` directly before
/// `.size NAME, .-NAME`, for NAME in `marked`. Identical directives inside
/// user inline asm (a hand-written function with its own CFI) are kept.
///
/// So does the one annotation the prologue writes for the synthesizer: a
/// Microsoft-ABI function saves `%rdi`, `%rsi` and `%xmm6..15`, which the
/// synthesizer cannot tell from an ordinary store, so each save is followed
/// by `# CFI_NONVOL_SAVE <register> <offset>`.  With unwind tables the
/// synthesizer turns the line into a `.cfi_offset`; without them nothing
/// consumed it, and every such function's assembly carried up to twelve
/// comment lines that the same function with tables does not have
/// (`check_cfi_invariants.sh`, rule 4, as soon as the corpus held a
/// Microsoft-ABI function).
fn strip_fn_boundary_markers(asm: &str, marked: &FxHashSet<String>) -> String {
    let mut out = String::with_capacity(asm.len());
    // Set after `NAME:` of a marked function: the next line should be the
    // generated `.cfi_startproc`.
    let mut expect_start = false;
    // From `NAME:` of a marked function to its `.size`, outside inline asm:
    // where a save annotation is the prologue's and not the user's comment.
    let mut in_marked = false;
    let mut in_app = false;
    let mut last_line_start: Option<(usize, bool)> = None;
    for line in asm.split_inclusive('\n') {
        let t = line.trim();
        if expect_start {
            expect_start = false;
            if t == ".cfi_startproc" {
                continue;
            }
        }
        match t {
            "#APP" => in_app = true,
            "#NO_APP" => in_app = false,
            _ if in_marked && !in_app && t.starts_with(cfi_synth::NONVOL_SAVE_MARKER) => continue,
            _ => {}
        }
        if let Some(name) = t.strip_suffix(':') {
            expect_start = marked.contains(name);
            in_marked |= expect_start;
        }
        if let Some(rest) = t.strip_prefix(".size ") {
            if let Some((name, expr)) = rest.split_once(',') {
                let name = name.trim();
                let expr = expr.trim();
                if marked.contains(name) && expr.strip_prefix(".-") == Some(name) {
                    in_marked = false;
                    if let Some((start, true)) = last_line_start {
                        out.truncate(start);
                    }
                }
            }
        }
        if !t.is_empty() {
            last_line_start = Some((out.len(), t == ".cfi_endproc"));
        }
        out.push_str(line);
    }
    out
}

/// Whether the x86 encoders may replace statements by cheaper instructions
/// with the same effect, as the assembler options say: `-Wa,-O0` not,
/// `-Wa,-O` and `-O1` and above the ones that cost no time, `-Wa,-Os` the
/// shorter ones at any cost, the last one given winning (GNU as has the
/// same options). Without one a text is assembled as written.
#[cfg(not(feature = "gcc_assembler"))]
fn x86_optimize(extra_args: &[String]) -> x86::assembler::Optimize {
    use x86::assembler::Optimize;
    extra_args
        .iter()
        .rev()
        .find_map(|argument| {
            let level = argument
                .strip_prefix("-Wa,")
                .unwrap_or(argument)
                .strip_prefix("-O")?;
            match level {
                "s" => Some(Optimize::Smaller),
                "" => Some(Optimize::Faster),
                _ => match level.parse::<u32>() {
                    Ok(0) => Some(Optimize::Never),
                    Ok(_) => Some(Optimize::Faster),
                    Err(_) => None,
                },
            }
        })
        .unwrap_or_default()
}

/// How far the statements of a generated x86 text are replaced by cheaper
/// instructions with the same effect (`x86::assembler::generated`): as far
/// as costs no time, or -- optimizing for size -- as far as saves a byte.
/// Not at all under `LCCC_NO_PEEPHOLE`, which is there to see the text as
/// the code generator wrote it.
/// The options that are rules about the finished x86 text.
fn late_text_rules(opts: &CodegenOptions, ia32: bool) -> x86_late_text::LateText {
    x86_late_text::LateText {
        sls: opts.harden_sls,
        cld: opts.cld,
        notrack_tables: opts.cf_protection_branch,
        thunks: opts.thunks,
        ia32,
    }
}

fn generated_optimize(opts: &CodegenOptions) -> x86::assembler::Optimize {
    use x86::assembler::Optimize;
    if std::env::var_os("LCCC_NO_PEEPHOLE").is_some() {
        Optimize::Never
    } else if opts.optimize_for_size {
        Optimize::Smaller
    } else {
        Optimize::Faster
    }
}

impl Target {
    /// Return the GCC-style target triple for this architecture.
    /// Used by configure scripts (via -dumpmachine) to detect the target.
    pub fn triple(&self) -> &'static str {
        match self {
            Target::X86_64 => "x86_64-linux-gnu",
            Target::I686 => "i686-linux-gnu",
            Target::Aarch64 => "aarch64-linux-gnu",
            Target::Riscv64 => "riscv64-linux-gnu",
        }
    }

    /// Return the dynamic linker path for this target.
    pub(crate) fn dynamic_linker(&self) -> &'static str {
        match self {
            Target::X86_64 => "/lib64/ld-linux-x86-64.so.2",
            Target::I686 => "/lib/ld-linux.so.2",
            Target::Aarch64 => "/lib/ld-linux-aarch64.so.1",
            Target::Riscv64 => "/lib/ld-linux-riscv64-lp64d.so.1",
        }
    }

    /// Return the implicit library search directories for this target.
    /// This is used by the driver to emit `LIBRARY_PATH=...` during verbose
    /// linking, which CMake parses to discover implicit link directories
    /// (needed for `find_library()` to locate libraries like libm in
    /// multiarch paths like /usr/lib/x86_64-linux-gnu/).
    pub(crate) fn implicit_library_paths(&self) -> String {
        #[cfg(not(feature = "gcc_linker"))]
        {
            common::builtin_library_paths(*self).join(":")
        }
        #[cfg(feature = "gcc_linker")]
        {
            let triple = self.triple();

            // GCC lib base paths and versions to probe
            let gcc_bases: &[&str] = match self {
                Target::X86_64 => &[
                    "/usr/lib/gcc/x86_64-linux-gnu",
                    "/usr/lib/gcc/x86_64-redhat-linux",
                    "/usr/lib64/gcc/x86_64-linux-gnu",
                ],
                Target::I686 => &[
                    "/usr/lib/gcc-cross/i686-linux-gnu",
                    "/usr/lib/gcc/i686-linux-gnu",
                    "/usr/lib/gcc/i386-linux-gnu",
                ],
                Target::Aarch64 => &[
                    "/usr/lib/gcc-cross/aarch64-linux-gnu",
                    "/usr/lib/gcc/aarch64-linux-gnu",
                ],
                Target::Riscv64 => &[
                    "/usr/lib/gcc-cross/riscv64-linux-gnu",
                    "/usr/lib/gcc/riscv64-linux-gnu",
                ],
            };

            let mut paths: Vec<String> = Vec::new();

            // Find GCC lib dir (contains crtbegin.o). Versions come from the
            // filesystem, newest first: a fixed release allowlist silently
            // missed Debian GCC 16 installations.
            'outer: for base in gcc_bases {
                for ver in common::gcc_versions_at(base) {
                    let dir = format!("{}/{}", base, ver);
                    if std::path::Path::new(&format!("{}/crtbegin.o", dir)).exists() {
                        paths.push(dir);
                        break 'outer;
                    }
                }
            }

            // Match the built-in linker's native-i686 multilib fallback rather
            // than reporting only /usr/lib to CMake on GCC16 multilib hosts.
            if matches!(self, Target::I686) && paths.is_empty() {
                for ver in common::gcc_versions_at("/usr/lib/gcc/x86_64-linux-gnu") {
                    let dir = format!("/usr/lib/gcc/x86_64-linux-gnu/{ver}/32");
                    if std::path::Path::new(&format!("{dir}/crtbegin.o")).exists() {
                        paths.push(dir);
                        break;
                    }
                }
            }
            if matches!(self, Target::I686) && std::path::Path::new("/usr/lib32/crt1.o").exists() {
                paths.push("/usr/lib32".to_string());
            }

            // Multiarch lib dirs
            let lib_dir = format!("/usr/lib/{}", triple);
            if std::path::Path::new(&lib_dir).exists() {
                paths.push(lib_dir);
            }
            let lib_alt = format!("/lib/{}", triple);
            if std::path::Path::new(&lib_alt).exists() {
                paths.push(lib_alt);
            }

            // Cross-compiler lib dirs
            let cross_lib = format!("/usr/{}/lib", triple);
            if std::path::Path::new(&cross_lib).exists() {
                paths.push(cross_lib);
            }

            // Generic fallback dirs
            for dir in &["/usr/lib", "/lib"] {
                if std::path::Path::new(dir).exists() {
                    paths.push(dir.to_string());
                }
            }

            paths.join(":")
        }
    }

    /// Whether this target uses 32-bit pointers (ILP32 data model).
    pub(crate) fn is_32bit(&self) -> bool {
        matches!(self, Target::I686)
    }

    /// Pointer size in bytes for this target.
    pub(crate) fn ptr_size(&self) -> usize {
        if self.is_32bit() { 4 } else { 8 }
    }

    /// ELF e_machine value for this target. Relocation-type number spaces are
    /// per ISA — classification of a reloc (e.g. TLS vs PLT call) must key off
    /// the machine, never off the pointer size (R_RISCV_CALL_PLT=19 collides
    /// with x86-64 R_X86_64_TLSGD=19).
    pub(crate) fn elf_machine(&self) -> u16 {
        match self {
            Target::I686 => elf::EM_386,
            Target::X86_64 => elf::EM_X86_64,
            Target::Aarch64 => elf::EM_AARCH64,
            Target::Riscv64 => elf::EM_RISCV,
        }
    }

    /// Get the assembler config for this target.
    /// Only used when the `gcc_assembler` feature is enabled for GCC fallback.
    #[cfg_attr(not(feature = "gcc_assembler"), allow(dead_code))]
    pub(crate) fn assembler_config(&self) -> common::AssemblerConfig {
        match self {
            Target::X86_64 => common::AssemblerConfig {
                command: "gcc",
                extra_args: &[],
            },
            Target::I686 => common::AssemblerConfig {
                command: "i686-linux-gnu-gcc",
                extra_args: &["-m32"],
            },
            Target::Aarch64 => common::AssemblerConfig {
                command: "aarch64-linux-gnu-gcc",
                extra_args: &["-march=armv8-a+crc+crypto"],
            },
            Target::Riscv64 => common::AssemblerConfig {
                command: "riscv64-linux-gnu-gcc",
                extra_args: &["-march=rv64gc", "-mabi=lp64d"],
            },
        }
    }

    /// Get the linker config for this target.
    pub(crate) fn linker_config(&self) -> common::LinkerConfig {
        // ELF e_machine constants (from elf.h):
        // EM_386 = 3, EM_AARCH64 = 183, EM_X86_64 = 62, EM_RISCV = 243
        match self {
            Target::X86_64 => common::LinkerConfig {
                command: "gcc",
                extra_args: &["-no-pie"],
                expected_elf_machine: 62, // EM_X86_64
                arch_name: "x86-64",
            },
            Target::I686 => common::LinkerConfig {
                command: "i686-linux-gnu-gcc",
                extra_args: &["-m32", "-no-pie"],
                expected_elf_machine: 3, // EM_386
                arch_name: "i686",
            },
            Target::Aarch64 => common::LinkerConfig {
                command: "aarch64-linux-gnu-gcc",
                // Use -no-pie to match non-PIC code generation.  The previous
                // default of -static prevented dlopen() of shared libraries
                // at runtime, breaking postgres extension loading.  The unit
                // test harness passes -static explicitly for QEMU user-mode.
                extra_args: &["-no-pie"],
                expected_elf_machine: 183, // EM_AARCH64
                arch_name: "aarch64",
            },
            Target::Riscv64 => common::LinkerConfig {
                command: "riscv64-linux-gnu-gcc",
                extra_args: &["-no-pie"],
                expected_elf_machine: 243, // EM_RISCV
                arch_name: "riscv64",
            },
        }
    }

    /// Generate assembly with full codegen options and optional source manager for debug info.
    /// When `source_mgr` is provided and `opts.debug_info` is true, the codegen emits
    /// .file/.loc directives for DWARF line number information.
    pub(crate) fn generate_assembly_with_opts_and_debug(
        &self,
        module: &IrModule,
        opts: &CodegenOptions,
        source_mgr: Option<&crate::common::source::SourceManager>,
    ) -> String {
        match self {
            Target::X86_64 => {
                // Interprocedural register allocation (`x86::codegen::ipa_ra`)
                // predicts each callee's clobbers from its pre-peephole text;
                // the final text is the ground truth. Generate, optimize,
                // verify; on a violated assumption regenerate with the
                // offending callees/callers excluded, and after
                // IPA_RA_MAX_ROUNDS failed rounds with IPA-RA off (which
                // verifies trivially), so no unverified assumption ships.
                // Off for runtime-patched code (mcount, patchable entries).
                const IPA_RA_MAX_ROUNDS: usize = 2;
                let ipa_wanted = !opts.ra_config.no_ipa_ra
                    && !opts.disable_regalloc
                    && opts.mcount.is_none()
                    && opts.patchable_function_entry.is_none();
                let opaque_symbols = x86::codegen::ipa_ra::module_opaque_symbols(module);
                let mut poisoned_callees = crate::common::fx_hash::FxHashSet::default();
                for func in &module.functions {
                    if !func.is_declaration
                        && zero_call_used_regs::effective_func_mode(
                            func,
                            module,
                            opts.zero_call_used_regs,
                        ) != zero_call_used_regs::ZeroCallUsedRegs::Skip
                    {
                        poisoned_callees.insert(func.name.clone());
                    }
                }
                let mut poisoned_callers = crate::common::fx_hash::FxHashSet::default();
                let mut round = 0usize;
                loop {
                    let mut cg = x86::X86Codegen::new_with_ra_config(opts.ra_config.clone());
                    cg.apply_options(opts);
                    cg.state.fpo_requested = opts.omit_frame_pointer;
                    cg.state.function_sections = opts.function_sections;
                    cg.state.min_function_alignment = opts.min_function_alignment;
                    cg.state.data_sections = opts.data_sections;
                    cg.ipa = x86::codegen::ipa_ra::IpaRaState::new(
                        ipa_wanted && round < IPA_RA_MAX_ROUNDS,
                        poisoned_callees.clone(),
                        poisoned_callers.clone(),
                        opts.ra_config.debug_ra,
                    )
                    .with_opaque_symbols(opaque_symbols.clone());
                    let raw = generation::generate_module_with_debug(
                        &mut cg,
                        module,
                        opts.debug_info,
                        source_mgr,
                    );
                    // The whole-file peephole rewrites every function's text,
                    // so it runs under an ISA legal in all of them.
                    cg.publish_peephole_isa();
                    // Escape hatch for bisecting a suspected peephole miscompile:
                    // LCCC_NO_PEEPHOLE=1 emits the pre-peephole assembly as it
                    // is -- with `vzeroupper` placed, which is no rewrite of
                    // what the code generator wrote but the rest of it.
                    let asm = if std::env::var_os("LCCC_NO_PEEPHOLE").is_some() {
                        let mut raw = raw;
                        x86_vzeroupper::place_vzeroupper(&mut raw, x86_vzeroupper::Markers::Keep);
                        x86::codegen::peephole::strip_volatile_markers(raw)
                    } else {
                        x86::codegen::peephole::peephole_optimize_with_config(
                            raw,
                            opts.ra_config.as_ref(),
                            opts.optimize_for_size,
                        )
                    };
                    x86::isa::set_current(opts.isa);
                    let asm = x86::codegen::peephole::lower_tls_call_markers(asm);
                    let asm = zero_call_used_regs::apply_zero_call_used_regs(
                        asm,
                        Target::X86_64,
                        module,
                        zero_call_used_regs::ZeroRegsConfig {
                            default_mode: opts.zero_call_used_regs,
                            avx: opts.isa.ymm,
                            apx: opts.apx,
                            fp_simd_allowed: opts.zero_call_used_regs_fp_simd,
                            global_regparm: opts.regparm,
                        },
                    );
                    let violations = x86::codegen::ipa_ra::verify(&asm, &cg.ipa);
                    if violations.is_empty() {
                        let asm = finish_fn_boundaries(
                            &asm,
                            &cg.state,
                            opts.emit_cfi,
                            cfi_synth::CfiArch::X86_64,
                        );
                        let asm = insert_fn_entry_locs(asm, &cg.state.fn_entry_locs);
                        let asm = x86_late_text::apply(
                            asm,
                            late_text_rules(opts, false),
                            &cg.state.ret_pop_frees_ecx,
                        );
                        break x86::assembler::generated::rewrite(asm, generated_optimize(opts));
                    }
                    if opts.ra_config.debug_ra {
                        lccc::cli::stderr_line(format_args!(
                            "[IPA-RA] round {round}: {violations:?}"
                        ));
                    }
                    poisoned_callees.extend(violations.callees);
                    poisoned_callers.extend(violations.callers);
                    round += 1;
                }
            }
            Target::I686 => {
                let mut cg = i686::I686Codegen::new_with_ra_config(opts.ra_config.clone());
                cg.apply_options(opts);
                cg.state.fpo_requested = opts.omit_frame_pointer;
                cg.state.function_sections = opts.function_sections;
                cg.state.min_function_alignment = opts.min_function_alignment;
                cg.state.data_sections = opts.data_sections;
                let raw = generation::generate_module_with_debug(
                    &mut cg,
                    module,
                    opts.debug_info,
                    source_mgr,
                );
                // Where `vzeroupper` stands (`x86_vzeroupper`).  In front of
                // the peephole here, which reads adjacent lines and is not to
                // learn the markers: they are taken out again.  It has always
                // seen the instruction where the code generator put it.
                let mut raw = raw;
                x86_vzeroupper::place_vzeroupper(&mut raw, x86_vzeroupper::Markers::Strip);
                // Same bisection escape hatch as x86-64: LCCC_NO_PEEPHOLE=1
                // emits the pre-peephole assembly verbatim. Without this the
                // i686 peepholes could not be ruled out when triaging a
                // miscompile (the flag silently did nothing on -m32).
                let optimized = if std::env::var_os("LCCC_NO_PEEPHOLE").is_some() {
                    peephole_common::strip_volatile_markers(raw)
                } else {
                    i686::codegen::peephole::peephole_optimize(raw)
                };
                let optimized = i686::codegen::peephole::lower_tls_call_markers(optimized);
                let optimized = zero_call_used_regs::apply_zero_call_used_regs(
                    optimized,
                    Target::I686,
                    module,
                    zero_call_used_regs::ZeroRegsConfig {
                        default_mode: opts.zero_call_used_regs,
                        avx: opts.isa.ymm,
                        apx: false,
                        fp_simd_allowed: opts.zero_call_used_regs_fp_simd,
                        global_regparm: opts.regparm,
                    },
                );
                let optimized = finish_fn_boundaries(
                    &optimized,
                    &cg.state,
                    opts.emit_cfi,
                    cfi_synth::CfiArch::I386,
                );
                let optimized = insert_fn_entry_locs(optimized, &cg.state.fn_entry_locs);
                let optimized = x86_late_text::apply(
                    optimized,
                    late_text_rules(opts, true),
                    &cg.state.ret_pop_frees_ecx,
                );
                if opts.code16gcc {
                    // 16-bit code, in which every size prefix is the other
                    // way round: as the code generator wrote it.
                    format!(".code16gcc\n{}", optimized)
                } else {
                    i686::assembler::rewrite_generated(optimized, generated_optimize(opts))
                }
            }
            Target::Aarch64 => {
                let mut cg = arm::ArmCodegen::new_with_ra_config(opts.ra_config.clone());
                cg.apply_options(opts);
                cg.state.fpo_requested = opts.omit_frame_pointer;
                cg.state.function_sections = opts.function_sections;
                cg.state.min_function_alignment = opts.min_function_alignment;
                cg.state.data_sections = opts.data_sections;
                let raw = generation::generate_module_with_debug(
                    &mut cg,
                    module,
                    opts.debug_info,
                    source_mgr,
                );
                let optimized = arm::codegen::peephole::peephole_optimize(raw);
                let optimized = zero_call_used_regs::apply_zero_call_used_regs(
                    optimized,
                    Target::Aarch64,
                    module,
                    zero_call_used_regs::ZeroRegsConfig {
                        default_mode: opts.zero_call_used_regs,
                        avx: false,
                        apx: false,
                        fp_simd_allowed: opts.zero_call_used_regs_fp_simd,
                        global_regparm: 0,
                    },
                );
                insert_fn_entry_locs(optimized, &cg.state.fn_entry_locs)
            }
            Target::Riscv64 => {
                let mut cg = riscv::RiscvCodegen::new_with_ra_config(opts.ra_config.clone());
                cg.apply_options(opts);
                cg.state.fpo_requested = opts.omit_frame_pointer;
                cg.state.function_sections = opts.function_sections;
                cg.state.min_function_alignment = opts.min_function_alignment;
                cg.state.data_sections = opts.data_sections;
                cg.emit_pre_directives();
                let raw = generation::generate_module_with_debug(
                    &mut cg,
                    module,
                    opts.debug_info,
                    source_mgr,
                );
                let optimized = if std::env::var_os("LCCC_NO_PEEPHOLE").is_some() {
                    riscv::codegen::peephole::strip_internal_markers(raw)
                } else {
                    riscv::codegen::peephole::peephole_optimize(raw)
                };
                let optimized = zero_call_used_regs::apply_zero_call_used_regs(
                    optimized,
                    Target::Riscv64,
                    module,
                    zero_call_used_regs::ZeroRegsConfig {
                        default_mode: opts.zero_call_used_regs,
                        avx: false,
                        apx: false,
                        fp_simd_allowed: opts.zero_call_used_regs_fp_simd,
                        global_regparm: 0,
                    },
                );
                insert_fn_entry_locs(optimized, &cg.state.fn_entry_locs)
            }
        }
    }

    /// Assemble text to object file with dynamic extra arguments.
    /// Used to pass through -mabi= and -march= flags from the CLI.
    ///
    /// When the `gcc_assembler` Cargo feature is enabled, uses GCC for assembling
    /// (with a warning). When disabled (default), uses the built-in assembler.
    /// `debug` selects the DWARF dialect for the `.loc` rows in `asm_text`
    /// (`-gdwarf-<N>` plus the language `-std=` implies); `None` means the
    /// driver emitted no debug records and the writer's default applies.
    pub(crate) fn assemble_with_extra(
        &self,
        asm_text: &str,
        output_path: &str,
        extra_args: &[String],
        debug: Option<elf::DwarfDebug>,
    ) -> Result<(), String> {
        // When gcc_assembler feature is enabled, GCC assembles the text and
        // produces its own debug sections; tell it which dialect to write and
        // let it keep its default (v5) when debugging is off.
        #[cfg(feature = "gcc_assembler")]
        {
            let mut args = extra_args.to_vec();
            if let Some(debug) = debug {
                // GCC assembles the text itself, so it builds the DWARF from the
                // `.loc` rows and knows nothing of the analysed types: the
                // dialect is all that can be delegated.
                args.push(format!("-gdwarf-{}", debug.config.version));
            }
            common::assemble_with_extra(&self.assembler_config(), asm_text, output_path, &args)
        }

        // Default (gcc_assembler disabled): use the built-in assembler
        #[cfg(not(feature = "gcc_assembler"))]
        {
            // Handle -Wa,--version: print GNU-compatible version string for
            // kernel build system's as-version.sh probe.
            if extra_args.iter().any(|a| a == "--version") {
                lccc::cli::stdout_line(format_args!(
                    "GNU assembler (Claude's C Compiler built-in) 2.42"
                ));
                return Ok(());
            }

            match self {
                Target::Aarch64 => arm::assembler::assemble(asm_text, output_path, debug),
                Target::X86_64 => x86::assembler::assemble_with(
                    asm_text,
                    output_path,
                    debug,
                    x86_optimize(extra_args),
                ),
                Target::Riscv64 => {
                    riscv::assembler::assemble_with_args(asm_text, output_path, extra_args, debug)
                }
                Target::I686 => i686::assembler::assemble_with(
                    asm_text,
                    output_path,
                    debug,
                    x86_optimize(extra_args),
                ),
            }
        }
    }

    /// Assemble in memory so `-S -g` can reuse the object writer's finalized
    /// DIE tree without a temporary file or a second debug-information model.
    pub(crate) fn assemble_bytes(
        &self,
        asm_text: &str,
        extra_args: &[String],
        debug: Option<elf::DwarfDebug>,
    ) -> Result<Vec<u8>, String> {
        #[cfg(feature = "gcc_assembler")]
        {
            let temporary = crate::common::temp_files::TempFile::try_new("lccc-debug", "unit", "o")
                .map_err(|error| error.to_string())?;
            let path = temporary.to_str().map_err(|error| error.to_string())?;
            self.assemble_with_extra(asm_text, path, extra_args, debug)?;
            return std::fs::read(path)
                .map_err(|error| format!("read assembled debug unit: {error}"));
        }
        #[cfg(not(feature = "gcc_assembler"))]
        match self {
            Target::Aarch64 => arm::assembler::assemble_bytes(asm_text, debug),
            Target::X86_64 => x86::assembler::assemble_bytes(asm_text, debug),
            Target::I686 => i686::assembler::assemble_bytes(asm_text, debug),
            Target::Riscv64 => riscv::assembler::assemble_bytes(asm_text, extra_args, debug),
        }
    }

    /// Link object files into executable.
    pub(crate) fn link(&self, object_files: &[&str], output_path: &str) -> Result<(), String> {
        self.link_with_args(object_files, output_path, &[])
    }

    /// Link object files with additional user-provided linker args.
    ///
    /// By default, uses the built-in native linker for all architectures.
    /// When the `gcc_linker` Cargo feature is enabled, GCC can be used as a
    /// fallback for operations the built-in linker doesn't support (e.g.,
    /// -shared, -r).
    pub(crate) fn link_with_args(
        &self,
        object_files: &[&str],
        output_path: &str,
        user_args: &[String],
    ) -> Result<(), String> {
        common::link_with_args(&self.linker_config(), object_files, output_path, user_args)
    }
}

#[cfg(test)]
mod fn_boundary_marker_tests {
    use super::strip_fn_boundary_markers;
    use crate::common::fx_hash::FxHashSet;

    fn marked(names: &[&str]) -> FxHashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn strips_only_generated_markers() {
        let asm = "    .type f, @function\nf:\n    .cfi_startproc\n    ret\n    .cfi_endproc\n    .size f, .-f\n\n";
        let out = strip_fn_boundary_markers(asm, &marked(&["f"]));
        assert_eq!(
            out,
            "    .type f, @function\nf:\n    ret\n    .size f, .-f\n\n"
        );
    }

    #[test]
    fn keeps_user_cfi_in_inline_asm() {
        // A hand-written function in top-level asm carries its own CFI and
        // is not in the marked set: every directive survives.
        let asm = "g:\n.cfi_startproc\nnop\n.cfi_endproc\n.size g, .-g\n\
                   f:\n    .cfi_startproc\n.cfi_startproc\nnop\n.cfi_endproc\n    ret\n    .cfi_endproc\n    .size f, .-f\n";
        let out = strip_fn_boundary_markers(asm, &marked(&["f"]));
        assert_eq!(
            out,
            "g:\n.cfi_startproc\nnop\n.cfi_endproc\n.size g, .-g\n\
             f:\n.cfi_startproc\nnop\n.cfi_endproc\n    ret\n    .size f, .-f\n"
        );
    }

    #[test]
    fn strips_the_save_annotations_of_a_generated_prologue() {
        // What a Microsoft-ABI prologue writes for the CFI synthesizer is
        // nobody's without unwind tables.  The same text in inline asm, in a
        // function the code generator did not write, and behind the function
        // is the user's comment and stays.
        let asm = "g:\n    # CFI_NONVOL_SAVE rdi -24\n    ret\n.size g, .-g\n\
                   f:\n    .cfi_startproc\n    pushq %rdi\n    # CFI_NONVOL_SAVE rdi -24\n\
                   \x20   movdqu %xmm6, -48(%rbp)\n    # CFI_NONVOL_SAVE xmm6 -64\n\
                   #APP\n    # CFI_NONVOL_SAVE rsi -32\n#NO_APP\n\
                   \x20   ret\n    .cfi_endproc\n    .size f, .-f\n\
                   \x20   # CFI_NONVOL_SAVE rdi -24\n";
        let out = strip_fn_boundary_markers(asm, &marked(&["f"]));
        assert_eq!(
            out,
            "g:\n    # CFI_NONVOL_SAVE rdi -24\n    ret\n.size g, .-g\n\
             f:\n    pushq %rdi\n    movdqu %xmm6, -48(%rbp)\n\
             #APP\n    # CFI_NONVOL_SAVE rsi -32\n#NO_APP\n\
             \x20   ret\n    .size f, .-f\n\
             \x20   # CFI_NONVOL_SAVE rdi -24\n"
        );
    }
}

#[cfg(test)]
mod fn_entry_loc_tests {
    use super::insert_fn_entry_locs;
    use crate::backend::state::FnEntryRows;
    use crate::common::fx_hash::FxHashMap;

    fn locs(entries: &[(&str, (u32, u32, u32))]) -> FxHashMap<String, FnEntryRows> {
        entries
            .iter()
            .map(|(n, l)| {
                (
                    (*n).to_string(),
                    FnEntryRows {
                        decl: None,
                        body: *l,
                    },
                )
            })
            .collect()
    }

    /// A declarator row precedes the body row, and both land after the label.
    #[test]
    fn declarator_row_precedes_the_body_row() {
        let asm = "f:\n.cfi_startproc\n    ret\n.cfi_endproc\n    .size f, .-f\n";
        let mut rows = locs(&[("f", (1, 17, 1))]);
        rows.get_mut("f").unwrap().decl = Some((1, 16, 5));
        let out = insert_fn_entry_locs(asm.to_string(), &rows);
        assert_eq!(
            out,
            "f:\n.loc 1 16 5 is_stmt 0\n.loc 1 17 1 is_stmt 1\n.cfi_startproc\n    ret\n\
             .cfi_endproc\n    .size f, .-f\n"
        );
    }

    /// The row goes right after the label, ahead of the CFI and prologue,
    /// for every recorded function; unrecorded ones are untouched.
    #[test]
    fn entry_row_follows_each_recorded_label() {
        let asm = ".type f, @function\nf:\n.cfi_startproc\n    pushq %rbp\n    ret\n\
                   .cfi_endproc\ng:\n    ret\nh:\n    ret";
        let out = insert_fn_entry_locs(
            asm.to_string(),
            &locs(&[("f", (1, 1, 25)), ("h", (2, 9, 3))]),
        );
        assert_eq!(
            out,
            ".type f, @function\nf:\n.loc 1 1 25\n.cfi_startproc\n    pushq %rbp\n    ret\n\
             .cfi_endproc\ng:\n    ret\nh:\n.loc 2 9 3\n    ret"
        );
    }

    /// Only the function's own (first) label: a same-named label in later
    /// top-level asm must not get a second, bogus entry row.
    #[test]
    fn only_the_first_label_is_annotated() {
        let out = insert_fn_entry_locs("f:\n    ret\nf:\n".to_string(), &locs(&[("f", (1, 2, 3))]));
        assert_eq!(out.matches(".loc").count(), 1);
        assert!(out.starts_with("f:\n.loc 1 2 3\n"));
    }

    #[test]
    fn no_rows_leaves_text_unchanged() {
        let asm = "f:\n    ret\n".to_string();
        assert_eq!(
            insert_fn_entry_locs(asm.clone(), &FxHashMap::default()),
            asm
        );
    }
}
