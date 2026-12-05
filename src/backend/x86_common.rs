//! Shared utilities for x86 and i686 backends.
//!
//! Both the x86-64 and i686 backends use the same x86 ISA family and share
//! register naming conventions, condition code mappings, and inline assembly
//! template parsing logic. This module provides shared free functions to
//! avoid duplicating these across both backends.

use crate::backend::inline_asm::{AsmOperand, AsmOperandKind};
use crate::common::types::IrType;
use crate::ir::intrinsics::IntrinsicOp;
use crate::ir::reexports::BlockId;
use std::borrow::Cow;
use std::fmt::Write;

/// How a `-mfunction-return=thunk-extern` function returns: the `ret` moves
/// into a thunk the kernel patches for the speculation mitigation in force,
/// and the function jumps there with its frame torn down, exactly where the
/// `ret` would stand.
///
/// The thunk returns to this function's caller and keeps every register a
/// return hands over -- GCC puts the jump wherever it would put a `ret`, and
/// the kernel patches it back into one where no mitigation needs it
/// (`apply_returns`).  To everything but the encoder the line *is* the
/// return, and both x86 peepholes classify it as one: it ends the function's
/// control flow, reads what a return reads and has no successor.  Read as a
/// jump to a symbol no label of the function defines, it was a transfer to an
/// unknown place, and register liveness gave up the whole function.
pub(crate) const RETURN_THUNK_JUMP: &str = "jmp __x86_return_thunk";

/// The x86-64 SIMD operations whose result is an integer the emitter leaves
/// in `%rax`: a mask, a lane, a conversion, a test, a sum.
///
/// Each of them reads its vector operands into `%xmm0`/`%xmm1` (or their
/// wider views), computes with those, `%k1` and `%rax`, and hands the result
/// to `store_rax_to`, which writes a register as readily as a slot. None of
/// that scratch is a register the allocator gives out, and the result is
/// written after the last operand is read, so the result may live in a
/// register, and may take the one an operand dies in.
///
/// In a slot, what nearly always follows read the slot back:
/// `_mm_movemask_epi8(_mm_cmpeq_epi8(a, b)) == 0xffff` was a store and a
/// compare against memory, with a frame for the slot.
///
/// The list is every operation of `X86Codegen::emit_simd_scalar` and the
/// eleven of `emit_intrinsic_impl` with the same shape; a test beside the
/// emitters (`integer_result_contract_tests`) runs each one with its result
/// in a register and holds it to the contract. The i686 emitters are others
/// and are not on it.
pub(crate) const X86_64_INTEGER_RESULTS: &[IntrinsicOp] = &[
    IntrinsicOp::CmpeqEpu8Mask128,
    IntrinsicOp::CmpeqEpu8Mask256,
    IntrinsicOp::CmpeqEpu8Mask512,
    IntrinsicOp::CmpEpi8Mask128,
    IntrinsicOp::CmpEpi8Mask256,
    IntrinsicOp::CmpEpi8Mask512,
    IntrinsicOp::CmpeqEpu16Mask512,
    IntrinsicOp::CmpEpu16Mask128,
    IntrinsicOp::CmpEpu16Mask256,
    IntrinsicOp::CmpEpi16Mask512,
    IntrinsicOp::CmpEpi16Mask128,
    IntrinsicOp::CmpEpi16Mask256,
    IntrinsicOp::CmpeqEpu32Mask512,
    IntrinsicOp::CmpEpu32Mask128,
    IntrinsicOp::CmpEpu32Mask256,
    IntrinsicOp::CmpEpi32Mask512,
    IntrinsicOp::CmpEpi32Mask128,
    IntrinsicOp::CmpEpi32Mask256,
    IntrinsicOp::CmpeqEpu64Mask512,
    IntrinsicOp::CmpEpu64Mask128,
    IntrinsicOp::CmpEpu64Mask256,
    IntrinsicOp::CmpEpi64Mask512,
    IntrinsicOp::CmpEpi64Mask128,
    IntrinsicOp::CmpEpi64Mask256,
    IntrinsicOp::MovemaskPs128,
    IntrinsicOp::MovemaskPd128,
    IntrinsicOp::MovemaskPs256,
    IntrinsicOp::MovemaskPd256,
    IntrinsicOp::ExtractPs128,
    IntrinsicOp::CvtSs2Si128,
    IntrinsicOp::CvtSd2Si128,
    IntrinsicOp::CvttSs2Si128,
    IntrinsicOp::CvttSd2Si128,
    IntrinsicOp::TestzPs128,
    IntrinsicOp::TestzPs256,
    IntrinsicOp::ReduceAddEpu32_512,
    IntrinsicOp::ReduceAddEpu64_512,
    IntrinsicOp::Pmovmskb128,
    IntrinsicOp::Pmovmskb256,
    IntrinsicOp::Testz128,
    IntrinsicOp::Pextrb128,
    IntrinsicOp::Pextrw128,
    IntrinsicOp::Pextrd128,
    IntrinsicOp::Pextrq128,
    IntrinsicOp::Cvtsi128Si32,
    IntrinsicOp::Cvtsi128Si64,
    IntrinsicOp::Cvtsd2Si64,
    IntrinsicOp::Cvtss2Si64,
];

/// The fixed operations above and the typed VTEST/VPTEST family share the
/// same scratch/landing contract. These tests return scalar flags, not a
/// vector home. Omitting them forced a store/reload (and a frame) whenever
/// their result was widened or used in arithmetic instead of returned as int.
/// Every public family member is exercised by `integer_result_contract_tests`.
pub(crate) fn x86_64_integer_result_in_accumulator(op: IntrinsicOp) -> bool {
    matches!(op, IntrinsicOp::AvxTest(_)) || X86_64_INTEGER_RESULTS.contains(&op)
}

/// Packed element shifts saturate by the full count, not its low byte.
/// Encoding a large/negative C int modulo 256 would incorrectly make 256 an
/// identity. 255 is an equivalent saturated count for every 16/32/64-bit
/// logical/arithmetic packed shift. Byte-lane shifts have a separate contract.
pub(super) fn packed_shift_immediate(count: i64) -> i64 {
    if (0..=255).contains(&count) {
        count
    } else {
        255
    }
}

pub(super) fn is_packed_element_shift(mnemonic: &str) -> bool {
    matches!(
        mnemonic,
        "psllw" | "pslld" | "psllq" | "psrlw" | "psrld" | "psrlq" | "psraw" | "psrad"
    )
}

/// Map GCC inline asm condition code suffix to x86 SETcc/Jcc suffix.
///
/// GCC's `=@cc<cond>` output constraint maps directly to x86 condition codes.
/// This mapping is identical for both x86-64 and i686.
pub(crate) fn gcc_cc_to_x86(cond: &str) -> &'static str {
    match crate::common::asm_constraints::cond_code(cond) {
        Some(entry) => entry.setcc,
        // Unreachable for any program this compiler accepts: `asm_validate`
        // diagnoses every `=@cc` suffix outside the shared table with GCC's own
        // `unknown 'asm' flag output` message, and an `@cc` operand is the only
        // way a condition code reaches this function. The historical `e`
        // fallback is kept deliberately: a backend must never panic on a
        // malformed constraint, and a diagnostic has already been issued where
        // the program was parsed. (Before the shared table, `pe`/`po` were
        // silently mapped here even though GCC and Clang both reject them,
        // which made this compiler encode a constraint no other compiler
        // accepts.)
        None => "e",
    }
}

/// Convert any x86 register name to its 32-bit variant.
///
/// Accepts both 64-bit (x86-64) and 32/16/8-bit (i686) register names.
/// For `r8`-`r15` (x86-64 only), appends `d` suffix (e.g., `r8` -> `r8d`).
pub(crate) fn reg_to_32<'a>(reg: &'a str) -> Cow<'a, str> {
    match reg {
        "rax" | "eax" | "ax" | "al" | "ah" => Cow::Borrowed("eax"),
        "rbx" | "ebx" | "bx" | "bl" | "bh" => Cow::Borrowed("ebx"),
        "rcx" | "ecx" | "cx" | "cl" | "ch" => Cow::Borrowed("ecx"),
        "rdx" | "edx" | "dx" | "dl" | "dh" => Cow::Borrowed("edx"),
        "rsi" | "esi" | "si" => Cow::Borrowed("esi"),
        "rdi" | "edi" | "di" => Cow::Borrowed("edi"),
        "rbp" | "ebp" | "bp" => Cow::Borrowed("ebp"),
        "rsp" | "esp" | "sp" => Cow::Borrowed("esp"),
        _ if reg.starts_with('r') => Cow::Owned(format!("{}d", reg)), // r8 -> r8d
        _ => Cow::Borrowed(reg),
    }
}

/// Convert any x86 register name to its 16-bit variant.
///
/// Accepts both 64-bit and 32/16/8-bit register names.
/// For `r8`-`r15` (x86-64 only), appends `w` suffix (e.g., `r8` -> `r8w`).
pub(crate) fn reg_to_16<'a>(reg: &'a str) -> Cow<'a, str> {
    match reg {
        "rax" | "eax" | "ax" | "al" | "ah" => Cow::Borrowed("ax"),
        "rbx" | "ebx" | "bx" | "bl" | "bh" => Cow::Borrowed("bx"),
        "rcx" | "ecx" | "cx" | "cl" | "ch" => Cow::Borrowed("cx"),
        "rdx" | "edx" | "dx" | "dl" | "dh" => Cow::Borrowed("dx"),
        "rsi" | "esi" | "si" => Cow::Borrowed("si"),
        "rdi" | "edi" | "di" => Cow::Borrowed("di"),
        "rbp" | "ebp" | "bp" => Cow::Borrowed("bp"),
        "rsp" | "esp" | "sp" => Cow::Borrowed("sp"),
        _ if reg.starts_with('r') => Cow::Owned(format!("{}w", reg)), // r8 -> r8w
        _ => Cow::Borrowed(reg),
    }
}

/// Convert any x86 register name to its 8-bit low variant.
///
/// Accepts both 64-bit and 32/16/8-bit register names.
/// For `r8`-`r15` (x86-64 only), appends `b` suffix (e.g., `r8` -> `r8b`).
///
/// Note: `rsi`/`rdi` map to `sil`/`dil` (which exist only in 64-bit mode).
/// The 32-bit forms `esi`/`edi` are NOT mapped to `sil`/`dil` because those
/// 8-bit registers don't exist on i686. When i686 passes `"esi"`, it falls
/// through to the default arm and returns the register unchanged (correct
/// behavior: i686 `esi`/`edi` lack 8-bit low forms).
pub(crate) fn reg_to_8l<'a>(reg: &'a str) -> Cow<'a, str> {
    match reg {
        "rax" | "eax" | "ax" | "al" => Cow::Borrowed("al"),
        "rbx" | "ebx" | "bx" | "bl" => Cow::Borrowed("bl"),
        "rcx" | "ecx" | "cx" | "cl" => Cow::Borrowed("cl"),
        "rdx" | "edx" | "dx" | "dl" => Cow::Borrowed("dl"),
        "rsi" => Cow::Borrowed("sil"),
        "rdi" => Cow::Borrowed("dil"),
        _ if reg.starts_with('r') => Cow::Owned(format!("{}b", reg)), // r8 -> r8b
        _ => Cow::Borrowed(reg),
    }
}

/// Convert any x86 register name to its 8-bit high variant.
///
/// Only the four legacy registers (a/b/c/d) have high-byte forms.
/// Falls back to the low-byte variant for all other registers.
pub(crate) fn reg_to_8h<'a>(reg: &'a str) -> Cow<'a, str> {
    match reg {
        "rax" | "eax" | "ax" | "ah" => Cow::Borrowed("ah"),
        "rbx" | "ebx" | "bx" | "bh" => Cow::Borrowed("bh"),
        "rcx" | "ecx" | "cx" | "ch" => Cow::Borrowed("ch"),
        "rdx" | "edx" | "dx" | "dh" => Cow::Borrowed("dh"),
        _ => reg_to_8l(reg), // fallback to low byte
    }
}

/// Substitute `%0`, `%1`, `%[name]`, `%k0`, `%b1`, `%w2`, `%q3`, `%h4`,
/// `%c0`, `%P0`, `%a0`, `%n0`, `%l[name]` etc. in an x86 asm template line.
///
/// This is the template parsing logic shared between x86-64 and i686. The
/// actual operand emission is delegated to the `emit_operand` callback, which
/// handles architecture-specific differences (e.g., RIP-relative addressing on
/// x86-64 vs. absolute addressing on i686, and different default register widths).
pub(crate) fn substitute_x86_asm_operands(
    line: &str,
    op_regs: &[String],
    op_names: &[Option<String>],
    op_is_memory: &[bool],
    op_mem_addrs: &[String],
    op_types: &[IrType],
    gcc_to_internal: &[usize],
    goto_labels: &[(String, BlockId)],
    op_imm_values: &[Option<i64>],
    op_imm_symbols: &[Option<String>],
    emit_operand: fn(
        result: &mut String,
        idx: usize,
        modifier: Option<char>,
        op_regs: &[String],
        op_is_memory: &[bool],
        op_mem_addrs: &[String],
        op_types: &[IrType],
        op_imm_values: &[Option<i64>],
        op_imm_symbols: &[Option<String>],
    ),
) -> String {
    // Dialect alternatives are NOT resolved here. `inline_asm::
    // expand_dialect_alternatives` owns that, once, on the whole template
    // before it is split into lines -- and it is the only place that knows
    // whether the statement is extended asm and whether the target even has
    // assembler dialects. A second resolver here used to run afterwards on
    // every line and unconditionally strip braces, which silently undid both
    // decisions: basic asm was expanded (GCC emits it verbatim) and `%{lit%}`
    // lost its escaped braces. One rule, one implementation.
    let mut result = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' && i + 1 < chars.len() {
            i += 1;
            // %% -> literal %
            if chars[i] == '%' {
                result.push('%');
                i += 1;
                continue;
            }
            // Check for x86 size/format modifiers:
            //   k (32), w (16), b (8-low), h (8-high), q (64), l (32-alt),
            //   c (raw constant), P (raw symbol), a (address), d (duplicate),
            //   x / t / g (vector register as xmm / ymm / zmm)
            // But 'l' followed by '[' may be a goto label reference %l[name]
            let mut modifier = None;
            if chars[i] == 'l'
                && i + 1 < chars.len()
                && chars[i + 1] == '['
                && !goto_labels.is_empty()
            {
                // This could be %l[name] goto label reference
                // Parse the name and check if it's a goto label first
                let saved_i = i;
                i += 1; // skip 'l'
                i += 1; // skip '['
                let name_start = i;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                let name: String = chars[name_start..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                } // skip ']'

                if let Some((_, block_id)) = goto_labels.iter().find(|(n, _)| n == &name) {
                    // It's a goto label — emit the assembly label
                    result.push_str(&block_id.to_string());
                    continue;
                }
                // Not a goto label — backtrack and treat as %l (32-bit modifier) + [name]
                i = saved_i;
                modifier = Some('l');
                i += 1; // skip 'l', will parse [name] below
            } else if chars[i] == 'l'
                && i + 1 < chars.len()
                && chars[i + 1].is_ascii_digit()
                && !goto_labels.is_empty()
            {
                // %l<N> could be a goto label positional reference
                let saved_i = i;
                i += 1; // skip 'l'
                let mut num = 0usize;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    num = num * 10 + (chars[i] as usize - '0' as usize);
                    i += 1;
                }
                // GCC numbers goto labels after all operands.
                // %l<N> where N >= num_operands refers to label (N - num_operands).
                let label_idx = num.wrapping_sub(gcc_to_internal.len());
                if label_idx < goto_labels.len() {
                    result.push_str(&goto_labels[label_idx].1.to_string());
                    continue;
                }
                // Not a valid label index — backtrack
                i = saved_i;
                modifier = Some('l');
                i += 1;
            } else if chars[i] == 'P' {
                // %P: raw symbol/value modifier (uppercase — always a modifier, never a register)
                if i + 1 < chars.len() && (chars[i + 1].is_ascii_digit() || chars[i + 1] == '[') {
                    modifier = Some('P');
                    i += 1;
                }
            } else if matches!(
                chars[i],
                'k' | 'w' | 'b' | 'h' | 'q' | 'l' | 'c' | 'a' | 'n' | 'd' | 'x' | 't' | 'g'
            ) && i + 1 < chars.len()
                && (chars[i + 1].is_ascii_digit() || chars[i + 1] == '[')
            {
                modifier = Some(chars[i]);
                i += 1;
            }

            if chars[i] == '[' {
                // Named operand: %[name] or %k[name]
                i += 1;
                let name_start = i;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                let name: String = chars[name_start..i].iter().collect();
                if i < chars.len() {
                    i += 1;
                } // skip ]

                let mut found = false;
                for (idx, op_name) in op_names.iter().enumerate() {
                    if let Some(n) = op_name {
                        if n == &name {
                            emit_operand(
                                &mut result,
                                idx,
                                modifier,
                                op_regs,
                                op_is_memory,
                                op_mem_addrs,
                                op_types,
                                op_imm_values,
                                op_imm_symbols,
                            );
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    result.push('%');
                    if let Some(m) = modifier {
                        result.push(m);
                    }
                    result.push('[');
                    result.push_str(&name);
                    result.push(']');
                }
            } else if chars[i].is_ascii_digit() {
                // Positional operand: %0, %1, %k2, etc.
                // GCC operand numbers skip synthetic "+" inputs, so map through gcc_to_internal
                let mut num = 0usize;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    num = num * 10 + (chars[i] as usize - '0' as usize);
                    i += 1;
                }
                // A plain `%N` whose index lands in the label slots is a
                // `goto` label, printed as its address.  gcc measures `%4`
                // with four operand slots and prints `$.L3` for it.
                if num >= gcc_to_internal.len() {
                    let label_idx = num - gcc_to_internal.len();
                    if label_idx < goto_labels.len() {
                        result.push('$');
                        result.push_str(&goto_labels[label_idx].1.to_string());
                        continue;
                    }
                }
                let internal_idx = if num < gcc_to_internal.len() {
                    gcc_to_internal[num]
                } else {
                    num // fallback: direct mapping
                };
                if internal_idx < op_regs.len() {
                    emit_operand(
                        &mut result,
                        internal_idx,
                        modifier,
                        op_regs,
                        op_is_memory,
                        op_mem_addrs,
                        op_types,
                        op_imm_values,
                        op_imm_symbols,
                    );
                } else {
                    result.push('%');
                    if let Some(m) = modifier {
                        result.push(m);
                    }
                    result.push_str(&num.to_string());
                }
            } else {
                // Not a recognized pattern, emit as-is (e.g. %rax, %eax, etc.)
                result.push('%');
                if let Some(m) = modifier {
                    result.push(m);
                }
                result.push(chars[i]);
                i += 1;
            }
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }
    result
}

/// Fail closed when a memory operand reaches template substitution without an
/// address string.
///
/// `AsmOperand::mem_addr` is empty in two very different situations: "not
/// resolved yet" (the normal state before phase 1f, and the permanent state for
/// targets whose memory operands are printed from registers, e.g. arm/riscv)
/// and "resolution failed". The x86 family prints the string verbatim, so the
/// second case used to substitute nothing at all and hand the assembler a
/// truncated instruction: Linux 6.18 mm/zsmalloc.c (`folio_trylock` ->
/// `test_and_set_bit_lock` -> `GEN_BINARY_RMWcc`) produced
/// `lock  btsq  $0,` and the assembler answered "expecting lockable
/// instruction after `lock'". Both x86 backends call this immediately after
/// phase 1f, where an empty address is always a bug.
pub(crate) fn assert_memory_operands_resolved(operands: &[AsmOperand], arch: &str) {
    for (i, op) in operands.iter().enumerate() {
        assert!(
            !matches!(op.kind, AsmOperandKind::Memory) || !op.mem_addr.is_empty(),
            "{arch} inline asm: memory operand {i} (name {:?}, constraint {:?}) still has \
             no address after operand resolution; substituting it would print an empty \
             operand and emit a truncated instruction",
            op.name,
            op.constraint,
        );
    }
}

/// Emit a single operand with modifier — shared logic for `%n`, `%c`/`%P`,
/// memory operands, symbol immediates, and normal immediates.
///
/// Returns `true` if the operand was fully handled by the shared code.
/// Returns `false` if the caller needs to handle the final register
/// formatting case (which differs between x86-64 and i686 due to different
/// default register widths and addressing modes for `%a` + symbol).
pub(crate) fn emit_operand_common(
    result: &mut String,
    idx: usize,
    modifier: Option<char>,
    op_regs: &[String],
    op_is_memory: &[bool],
    op_mem_addrs: &[String],
    op_imm_values: &[Option<i64>],
    op_imm_symbols: &[Option<String>],
) -> bool {
    // GCC's 'd' modifier (i386 `print_operand` case 'd', "duplicate operand
    // for AVX instruction") prints a REGISTER operand twice, separated by
    // ", ", when the TU has AVX — that is how glibc's math-inline-asm.h turns
    // the two-operand template `%vdivss %1, %d0` into the three-operand VEX
    // form `vdivss %xmm1, %xmm0, %xmm0`.  Without AVX the operand is printed
    // once (`divss %xmm1, %xmm0`); the ISA decision is made by the caller,
    // which rewrites `%dN` to `%N` before the template reaches this parser
    // (see `X86Codegen::substitute_template_line`), so a `'d'` seen here
    // always duplicates.  Memory and immediate operands print once.
    // Measured against gcc 16.2 -mavx: `# %d0` with "+r"(long) →
    // `%rax, %ax` (GCC's second copy is a HImode quirk of the RTL printer;
    // no instruction consumes it — lccc prints the natural width twice),
    // "+x"(float) → `%xmm0, %xmm0`, "m" → `(%rdi)`; without -mavx →
    // `%rax`.  The old implementation printed the register once in every
    // mode, producing `vdivss %xmm1, %xmm0` — a spelling GAS rejects
    // ("number of operands mismatch") that only the builtin assembler's
    // leniency kept alive.
    if modifier == Some('d') {
        if op_is_memory[idx] {
            result.push_str(&op_mem_addrs[idx]);
            return true;
        }
        let has_symbol = op_imm_symbols.get(idx).and_then(|s| s.as_ref());
        let has_imm = op_imm_values.get(idx).and_then(|v| v.as_ref());
        if let Some(sym) = has_symbol {
            let _ = write!(result, "${}", sym);
            return true;
        }
        if let Some(imm) = has_imm {
            let _ = write!(result, "${}", imm);
            return true;
        }
        // Register: caller formats it at the operand's natural width and
        // then duplicates (see `emit_operand_with_modifier`).
        return false;
    }
    let is_raw = matches!(modifier, Some('c') | Some('P'));
    let is_neg = modifier == Some('n');
    let has_symbol = op_imm_symbols.get(idx).and_then(|s| s.as_ref());
    let has_imm = op_imm_values.get(idx).and_then(|v| v.as_ref());

    if is_neg {
        // %n: emit the negated constant value (no $ prefix)
        if let Some(&imm) = has_imm {
            result.push_str(&imm.wrapping_neg().to_string());
        } else {
            // Fallback: emit as-is if not an immediate (shouldn't happen with correct usage)
            result.push_str(&op_regs[idx]);
        }
        return true;
    }

    if is_raw {
        // %c / %P: emit raw value without $ or % prefix
        if let Some(sym) = has_symbol {
            result.push_str(sym);
        } else if let Some(imm) = has_imm {
            result.push_str(&imm.to_string());
        } else if op_is_memory[idx] {
            result.push_str(&op_mem_addrs[idx]);
        } else {
            // Register: emit without % prefix
            result.push_str(&op_regs[idx]);
        }
        return true;
    }

    if op_is_memory[idx] {
        // Memory operand — emit the pre-computed mem_addr string
        result.push_str(&op_mem_addrs[idx]);
        return true;
    }

    if modifier != Some('a') {
        // Not %a modifier — handle symbol/immediate cases
        if let Some(sym) = has_symbol {
            let _ = write!(result, "${}", sym);
            return true;
        }
        if let Some(imm) = has_imm {
            let _ = write!(result, "${}", imm);
            return true;
        }
    }

    // Not handled: %a modifier, or register operand needing arch-specific formatting
    false
}

/// The 231-family scalar FMA mnemonic for the sign algebra
/// `dest = (np ? -1 : 1) * (lhs * rhs) + (na ? -1 : 1) * acc`.
///
/// The x86 naming composes exactly: `n` negates the PRODUCT, `sub`
/// subtracts the ADDEND, so
/// `(false,false) vfmadd · (false,true) vfmsub · (true,false) vfnmadd ·
/// (true,true) vfnmsub`, each with the 231 form number and an `sd`/`ss`
/// suffix by lane width. Both the x86-64 and i686 backends lower the
/// four signed FMA3 families through this one table (the i686 arm used
/// to inline its own copy — three sites drifted in step only by luck).
pub(crate) fn fma231_mnemonic(
    negate_product: bool,
    negate_addend: bool,
    is_f64: bool,
) -> &'static str {
    match (negate_product, negate_addend, is_f64) {
        (false, false, true) => "vfmadd231sd",
        (false, false, false) => "vfmadd231ss",
        (false, true, true) => "vfmsub231sd",
        (false, true, false) => "vfmsub231ss",
        (true, false, true) => "vfnmadd231sd",
        (true, false, false) => "vfnmadd231ss",
        (true, true, true) => "vfnmsub231sd",
        (true, true, false) => "vfnmsub231ss",
    }
}

/// x86/i686 prefetch-ISA permissions resolved by the driver
/// (`Driver::resolved_prefetch_sse` / `Driver::resolved_prfchw` /
/// `Driver::resolved_movrs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct X86PrefetchIsa {
    /// `prefetchnta/t0/t1/t2` (`0F 18 /0-3`) are legal.
    pub(crate) sse: bool,
    /// `prefetchw` (`0F 0D /1`) is legal.
    pub(crate) prfchw: bool,
    /// `prefetchrst2` (`0F 18 /4`) is legal.
    pub(crate) movrs: bool,
}

/// The x86/i686 instruction for an `IntrinsicOp::Prefetch` payload, or
/// `None` when the target has no legal prefetch form for it (the hint is
/// then dropped — always semantics-preserving).
///
/// GCC 16.2 parity, measured for all twelve `(rw, locality)` pairs
/// (`scripts/check_x86_prefetch.py` measures them again on every run):
/// write intent becomes `prefetchw` exactly when PRFCHW is enabled (for
/// every locality); a shared read of locality 1 becomes `prefetchrst2`
/// exactly when MOVRS is enabled; otherwise every hint shares the locality
/// table (0 → `nta`, 1 → `t2`, 2 → `t1`, 3 → `t0`).
pub(crate) fn prefetch_mnemonic(payload: u8, isa: X86PrefetchIsa) -> Option<&'static str> {
    let hint = crate::ir::reexports::PrefetchHint::decode(payload);
    if hint.write && isa.prfchw {
        return Some("prefetchw");
    }
    if hint.shared && hint.locality == 1 && isa.movrs {
        return Some("prefetchrst2");
    }
    if !isa.sse {
        return None;
    }
    Some(match hint.locality {
        0 => "prefetchnta",
        1 => "prefetcht2",
        2 => "prefetcht1",
        _ => "prefetcht0",
    })
}

#[cfg(test)]
mod prefetch_mnemonic_tests {
    use super::{X86PrefetchIsa, prefetch_mnemonic};
    use crate::ir::reexports::PrefetchHint;

    const LOCALITY: [&str; 4] = ["prefetchnta", "prefetcht2", "prefetcht1", "prefetcht0"];

    fn p(write: bool, loc: u8) -> u8 {
        PrefetchHint::new(write, loc).encode()
    }

    /// GCC 16.2, x86-64 baseline and `-m32 -msse`: read and write share the
    /// locality table (defect 15: write used to collapse onto `prefetcht0`).
    #[test]
    fn without_prfchw_write_hints_keep_their_locality() {
        let isa = X86PrefetchIsa {
            sse: true,
            ..X86PrefetchIsa::default()
        };
        for loc in 0..4u8 {
            assert_eq!(
                prefetch_mnemonic(p(false, loc), isa),
                Some(LOCALITY[loc as usize])
            );
            assert_eq!(
                prefetch_mnemonic(p(true, loc), isa),
                Some(LOCALITY[loc as usize])
            );
        }
    }

    /// GCC 16.2 `-mprfchw` / `-march=raptorlake`: every write hint is
    /// `prefetchw`, read hints are unchanged.
    #[test]
    fn with_prfchw_write_hints_are_prefetchw() {
        for sse in [true, false] {
            for movrs in [true, false] {
                let isa = X86PrefetchIsa {
                    sse,
                    prfchw: true,
                    movrs,
                };
                for loc in 0..4u8 {
                    assert_eq!(prefetch_mnemonic(p(true, loc), isa), Some("prefetchw"));
                }
            }
        }
    }

    /// GCC 16.2 `-mmovrs` (and `-march=diamondrapids`, `-march=novalake`):
    /// `__builtin_prefetch(p, 2, 1)` and `_mm_prefetch(p, _MM_HINT_RST2)`
    /// are `prefetchrst2`. The other three localities of a shared read, and
    /// every read and write, are what they are without MOVRS. The hint was
    /// lowered as a read, so the instruction was never selected.
    #[test]
    fn with_movrs_a_shared_read_of_locality_one_is_prefetchrst2() {
        for prfchw in [true, false] {
            let isa = X86PrefetchIsa {
                sse: true,
                prfchw,
                movrs: true,
            };
            let plain = X86PrefetchIsa {
                movrs: false,
                ..isa
            };
            for loc in 0..4u8 {
                let shared = PrefetchHint::shared_read(loc).encode();
                let expected = if loc == 1 {
                    "prefetchrst2"
                } else {
                    LOCALITY[loc as usize]
                };
                assert_eq!(prefetch_mnemonic(shared, isa), Some(expected));
                // Without MOVRS a shared read is a read.
                assert_eq!(
                    prefetch_mnemonic(shared, plain),
                    Some(LOCALITY[loc as usize])
                );
                for write in [true, false] {
                    assert_eq!(
                        prefetch_mnemonic(p(write, loc), isa),
                        prefetch_mnemonic(p(write, loc), plain)
                    );
                }
            }
        }
    }

    /// GCC 16.2 `-m32 -march=i686 -mmovrs`: the one hint with an
    /// instruction is the shared read of locality 1; the SSE forms are
    /// still not there.
    #[test]
    fn movrs_alone_has_one_prefetch_instruction() {
        let isa = X86PrefetchIsa {
            movrs: true,
            ..X86PrefetchIsa::default()
        };
        for payload in 0u8..16 {
            let expected =
                (payload == PrefetchHint::shared_read(1).encode()).then_some("prefetchrst2");
            assert_eq!(
                prefetch_mnemonic(payload, isa),
                expected,
                "payload {payload}"
            );
        }
    }

    /// Defect 14: GCC emits nothing for `-m32` without SSE/PRFCHW.
    #[test]
    fn without_any_prefetch_isa_nothing_is_emitted() {
        let isa = X86PrefetchIsa::default();
        for payload in 0u8..=255 {
            assert_eq!(prefetch_mnemonic(payload, isa), None);
        }
    }

    #[test]
    fn every_payload_has_a_defined_mnemonic() {
        for movrs in [true, false] {
            let isa = X86PrefetchIsa {
                sse: true,
                prfchw: false,
                movrs,
            };
            for payload in 0u8..=255 {
                // Four bits are the hint; the rest is ignored.
                assert_eq!(
                    prefetch_mnemonic(payload, isa),
                    prefetch_mnemonic(payload & 15, isa)
                );
                assert!(prefetch_mnemonic(payload, isa).is_some());
            }
        }
    }

    /// The payload round-trips, and a payload that names write intent and a
    /// shared read at once decodes as the write.
    #[test]
    fn the_payload_is_three_facts_in_four_bits() {
        for loc in 0..4u8 {
            for hint in [
                PrefetchHint::new(false, loc),
                PrefetchHint::new(true, loc),
                PrefetchHint::shared_read(loc),
            ] {
                assert_eq!(PrefetchHint::decode(hint.encode()), hint);
                assert!(hint.encode() < 16);
                assert!(!(hint.write && hint.shared));
            }
            assert_eq!(PrefetchHint::of_rw(0, loc), PrefetchHint::new(false, loc));
            assert_eq!(PrefetchHint::of_rw(1, loc), PrefetchHint::new(true, loc));
            assert_eq!(PrefetchHint::of_rw(2, loc), PrefetchHint::shared_read(loc));
            assert_eq!(PrefetchHint::decode(12 | loc), PrefetchHint::new(true, loc));
        }
    }
}

#[cfg(test)]
mod packed_shift_count_tests {
    use super::packed_shift_immediate;

    #[test]
    fn immediate_encoding_preserves_saturation_instead_of_wrapping() {
        for count in [
            -512,
            -256,
            -1,
            256,
            257,
            512,
            i32::MAX as i64,
            i32::MIN as i64,
        ] {
            assert_eq!(packed_shift_immediate(count), 255);
        }
        for count in 0..=255 {
            assert_eq!(packed_shift_immediate(count), count);
        }
    }
}

#[cfg(test)]
mod substitution_layering_tests {
    //! Dialect resolution belongs to `inline_asm::expand_dialect_alternatives`,
    //! which alone knows whether the statement is extended asm and whether the
    //! target has assembler dialects. A second resolver used to live in this
    //! file and ran after it on every line, unconditionally stripping braces:
    //! that undid both decisions, so basic asm was expanded (GCC emits it
    //! verbatim) and `%{lit%}` lost its escaped braces. These tests fail if a
    //! brace-touching pass is ever reintroduced at this layer.
    use super::substitute_x86_asm_operands;
    use crate::common::types::IrType;

    fn noop_operand(
        _result: &mut String,
        _idx: usize,
        _modifier: Option<char>,
        _op_regs: &[String],
        _op_is_memory: &[bool],
        _op_mem_addrs: &[String],
        _op_types: &[IrType],
        _op_imm_values: &[Option<i64>],
        _op_imm_symbols: &[Option<String>],
    ) {
    }

    fn substitute(line: &str) -> String {
        substitute_x86_asm_operands(
            line,
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            noop_operand,
        )
    }

    #[test]
    fn braces_reach_the_substitutor_output_untouched() {
        for line in [
            "mov{l} %eax, %ebx",
            "no{p|q}",
            "nop # {lit}",
            "ld1 {v0.4s}, [x0]",
            "nop {|}",
            "nop {}",
        ] {
            assert_eq!(substitute(line), line, "{line:?}");
        }
    }

    #[test]
    fn percent_substitution_still_happens_here() {
        // `%%` is this layer's job, and must survive exactly once.
        assert_eq!(substitute("mov %%eax, %%ebx"), "mov %eax, %ebx");
        assert_eq!(substitute("nop # {a|b} %%ecx"), "nop # {a|b} %ecx");
    }

    #[test]
    fn multibyte_text_survives_substitution() {
        let line = "# caf\u{e9} \u{20ac} \u{1f980} {v0.4s} %%eax";
        assert_eq!(
            substitute(line),
            "# caf\u{e9} \u{20ac} \u{1f980} {v0.4s} %eax"
        );
    }
}

/// Operand roles for a packed/vector FMA3 instruction, per the Intel SDM.
///
/// FMA3's digit triple is not a flavour of one instruction: each names a
/// DIFFERENT assignment of the destination register to `vfmadd132ps`,
/// `vfmadd213ps` and `vfmadd231ps`. The pseudocode is
///
/// ```text
/// 132:  dst = dst  * src3 + src2     destination is multiplicand 1
/// 213:  dst = src2 * dst  + src3     destination is multiplicand 2
/// 231:  dst = src2 * src3 + dst      destination is the ADDEND
/// ```
///
/// so an emitter that places `args = [a, b, c]` for `a*b + c` in one fixed
/// assignment gets exactly one of the three right. Measured consequences with
/// `a=3, b=5, c=7` (all three owe 22.0) are in `fma_role_digits`'s callers.
///
/// Lives here rather than in either backend because BOTH backends emit these
/// and the placement is a property of the instruction, not of the target: the
/// 32-bit backend emitted `vfmadd213ps %ymm1, %ymm2, %ymm0` -- the 132
/// placement -- for all six ops, mis-computing 213 and 231 on any AVX2-capable
/// i686 target while x86-64 had been fixed.
///
/// `#[derive(PartialEq, Eq)]` so tests can compare roles directly instead of
/// matching on names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FmaRoleOrder {
    /// `rm = b, vvvv = c, dst = a` -- computes `a*b + c` when the destination
    /// holds `a`. This is the 132 placement.
    RmBVvvvCDstA,
    /// `rm = c, vvvv = a, dst = b` -- computes `a*b + c` when the destination
    /// holds `b` and the ADDEND sits in the first source slot.
    RmCVvvvADstB,
    /// `rm = b, vvvv = a, dst = c` -- computes `a*b + c` when the destination
    /// holds the addend, which is what 231 is for.
    RmBVvvvADstC,
}

/// The operation digits of a `vfmadd{digits}{ps,pd}[v]{width}` mnemonic.
///
/// Only the digits between the `fmadd` prefix and the first non-digit are the
/// operation field. Collecting every digit in the string would splice the
/// width suffix into it: `vfmadd213ps128` would read as `"213128"`, miss both
/// arms and take the 132 default -- silently reintroducing the very defect the
/// per-digit placement exists to fix. The table keys are
/// `fmadd{digits}ps128` and `vfmadd{digits}ps256`/`...512` (see
/// `expr_builtins_lcccsimd`), so the operation field always starts right after
/// `fmadd`.
pub(crate) fn fma_role_digits(mnemonic: &str) -> &str {
    // The stem is part of the contract, not an implementation detail: the
    // digits only start after the WHOLE mnemonic stem.  Matching just `fmadd`
    // worked while `fmadd` was the only family; `vfmsub132ps` then had no
    // match at all and `vfmaddsub213ps` left `sub213ps`, whose first character
    // is not a digit, so both decoded to `""` and fell through to the 132
    // default.  For `sub`-family 213/231 spellings that default is the WRONG
    // placement, i.e. exactly the silent mis-computation the per-digit
    // placement exists to prevent.  Longest stem first: `fmaddsub` must win
    // over `fmadd`.
    let mut rest = mnemonic.strip_prefix('v').unwrap_or(mnemonic);
    for stem in [
        "fnmaddsub",
        "fnmsubadd",
        "fmaddsub",
        "fmsubadd",
        "fnmadd",
        "fnmsub",
        "fmadd",
        "fmsub",
    ] {
        if let Some(tail) = rest.strip_prefix(stem) {
            rest = tail;
            break;
        }
    }
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    &rest[..end]
}

/// Map a `vfmadd{digits}{ps,pd}[v]{width}` mnemonic onto its role order.
///
/// Anything unrecognised gets the 132 placement: it is the one every public
/// `_mm_fmadd_*` macro uses, so a new or misspelled mnemonic keeps the
/// conservative mapping rather than picking up an arbitrary permutation.
pub(crate) fn fma_role_order(mnemonic: &str) -> FmaRoleOrder {
    match fma_role_digits(mnemonic) {
        "213" => FmaRoleOrder::RmCVvvvADstB,
        "231" => FmaRoleOrder::RmBVvvvADstC,
        _ => FmaRoleOrder::RmBVvvvCDstA,
    }
}

#[cfg(test)]
mod fma_role_tests {
    use super::{FmaRoleOrder, fma_role_digits, fma_role_order};

    /// Every mnemonic shape either backend can hand `fma_role_order`, with the
    /// role it must decode to.
    ///
    /// The width-suffixed rows are the regression that mattered: reading every
    /// digit in the mnemonic turned `vfmadd213ps128` into `"213128"`, which
    /// missed both arms and fell through to the 132 placement -- silently
    /// mis-computing 213 exactly the way the un-fixed emitter did. Both suffix
    /// conventions are covered because the table really does use both
    /// (128-bit keys carry no `v`; 256/512 keep it).
    #[test]
    fn every_mnemonic_shape_decodes_to_its_own_placement() {
        for (mnemonic, want) in [
            // Bare operation field: what the emit sites pass.
            ("vfmadd132ps", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmadd213ps", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231ps", FmaRoleOrder::RmBVvvvADstC),
            // 128-bit table keys.
            ("fmadd132ps128", FmaRoleOrder::RmBVvvvCDstA),
            ("fmadd213ps128", FmaRoleOrder::RmCVvvvADstB),
            ("fmadd231pd128", FmaRoleOrder::RmBVvvvADstC),
            ("fmadd213pd128", FmaRoleOrder::RmCVvvvADstB),
            // 256/512-bit table keys.
            ("vfmadd132ps256", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmadd213ps256", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231pd256", FmaRoleOrder::RmBVvvvADstC),
            ("vfmadd213pd512", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231ps512", FmaRoleOrder::RmBVvvvADstC),
            // Every other stem the headers emit, in all three widths: the
            // digits start after the WHOLE stem, so the `fmsub`/`fnmadd`/
            // `fmaddsub` forms must decode their own placement instead of
            // falling back to 132 (which is only correct for the 132 spelling).
            ("vfmsub132ps", FmaRoleOrder::RmBVvvvCDstA),
            ("vfnmadd213ps", FmaRoleOrder::RmCVvvvADstB),
            ("vfnmsub231pd", FmaRoleOrder::RmBVvvvADstC),
            ("vfmaddsub213ps", FmaRoleOrder::RmCVvvvADstB),
            ("vfmsubadd231pd", FmaRoleOrder::RmBVvvvADstC),
            ("fmaddsub132ps128", FmaRoleOrder::RmBVvvvCDstA),
            ("fnmadd231ps128", FmaRoleOrder::RmBVvvvADstC),
            ("fmsub132sd128", FmaRoleOrder::RmBVvvvCDstA),
            ("vfnmadd213pd256", FmaRoleOrder::RmCVvvvADstB),
            ("vfmaddsub231ps512", FmaRoleOrder::RmBVvvvADstC),
            // The `...v{width}` shape the 256-bit dispatch used to present.
            ("vfmadd213pdv256", FmaRoleOrder::RmCVvvvADstB),
            ("vfmadd231psv512", FmaRoleOrder::RmBVvvvADstC),
            // Fallbacks: unknown digits, no digits, and a non-FMA name must
            // all take the conservative 132 placement rather than inventing a
            // permutation.
            ("vfmadd999ps", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmaddps", FmaRoleOrder::RmBVvvvCDstA),
            ("vfmaddsoftps", FmaRoleOrder::RmBVvvvCDstA),
            ("", FmaRoleOrder::RmBVvvvCDstA),
        ] {
            assert_eq!(fma_role_order(mnemonic), want, "`{mnemonic}`");
        }
    }

    /// Only the operation field is extracted: a width suffix must never join
    /// it.
    #[test]
    fn only_the_operation_digits_are_extracted() {
        assert_eq!(fma_role_digits("vfmadd132ps"), "132");
        assert_eq!(fma_role_digits("vfmadd213ps128"), "213");
        assert_eq!(fma_role_digits("vfmadd231pd512"), "231");
        assert_eq!(fma_role_digits("vfmadd213pdv256"), "213");
        // Every stem the headers emit, not just `fmadd`: a `sub`-family name
        // used to yield an empty field (and therefore the 132 default) for ALL
        // of its spellings.
        assert_eq!(fma_role_digits("vfmsub132ps"), "132");
        assert_eq!(fma_role_digits("vfnmadd231pd256"), "231");
        assert_eq!(fma_role_digits("vfmaddsub213ps"), "213");
        assert_eq!(fma_role_digits("vfmsubadd132ps512"), "132");
        assert_eq!(fma_role_digits("fmsub132ss128"), "132");
        // A name with no stem and no digits still yields an empty field rather
        // than a panic, which keeps the 132 default.
        assert_eq!(fma_role_digits(""), "");
        assert_eq!(fma_role_digits("vxorps256"), "");
    }

    /// The table is only worth anything if the three placements really compute
    /// `a*b + c`. Evaluate each role assignment against the SDM's pseudocode
    /// for its digit triple, for several inputs, instead of comparing names to
    /// names.
    #[test]
    fn every_placement_computes_a_times_b_plus_c() {
        /// SDM pseudocode, with `dst`/`src2`(=vvvv)/`src3`(=rm) as named slots.
        fn sdm(digits: &str, dst: f64, src2: f64, src3: f64) -> f64 {
            match digits {
                "132" => dst * src3 + src2,
                "213" => src2 * dst + src3,
                "231" => src2 * src3 + dst,
                other => panic!("no FMA3 pseudocode for {other}"),
            }
        }
        for (a, b, c) in [
            (3.0, 5.0, 7.0),
            (1.0, 0.0, 0.0),
            (-2.0, 4.5, -0.5),
            (1e300, 1e-300, 2.0),
        ] {
            for (digits, role) in [
                ("132", FmaRoleOrder::RmBVvvvCDstA),
                ("213", FmaRoleOrder::RmCVvvvADstB),
                ("231", FmaRoleOrder::RmBVvvvADstC),
            ] {
                // Slot contents: register 0 holds `a`, 1 `b`, 2 `c`.
                let regs = [a, b, c];
                let slot = |name: &str| match name {
                    "a" => regs[0],
                    "b" => regs[1],
                    _ => regs[2],
                };
                let (rm, vvvv, dst) = match role {
                    FmaRoleOrder::RmBVvvvCDstA => ("b", "c", "a"),
                    FmaRoleOrder::RmCVvvvADstB => ("c", "a", "b"),
                    FmaRoleOrder::RmBVvvvADstC => ("b", "a", "c"),
                };
                let got = sdm(digits, slot(dst), slot(vvvv), slot(rm));
                let want = a * b + c;
                assert_eq!(got, want, "{digits} with a={a} b={b} c={c}");
            }
        }
    }
}

/// The integer an emitter writes as an instruction's immediate.
///
/// Fails closed. An operand that is no integer constant used to be read as
/// 0, so the instruction was assembled with `$0` and nothing said so:
/// `vpclmulqdq $0` for every selector at -O0, `pshufd $0` for a control
/// word that is a variable, each found only when a program computed
/// something else. The lowering owns the diagnostic ("the last argument must
/// be an 8-bit immediate", `x86_immediate`) and hands every constant
/// expression over as a constant; an operand that is none here breaks that
/// contract, and the assertion names the breach where a wrong immediate hid
/// it. `scripts/x86_intrinsic_values.py` asks for every intrinsic with a
/// value where GCC wants a constant, so that no call a program can write
/// gets this far.
#[must_use]
pub(crate) fn immediate_operand(op: &crate::ir::reexports::Operand) -> i64 {
    use crate::ir::reexports::Operand;
    let value = match op {
        Operand::Const(constant) => constant
            .to_i128()
            .and_then(|value| i64::try_from(value).ok()),
        Operand::Value(_) => None,
    };
    assert!(
        value.is_some(),
        "x86 immediate operand is not an integer constant of 64 bits: {op:?}"
    );
    value.unwrap_or_default()
}

#[cfg(test)]
mod immediate_operand_tests {
    use super::immediate_operand;
    use crate::ir::reexports::{IrConst, Operand, Value};

    #[test]
    fn an_integer_constant_of_any_width_is_its_value() {
        for (constant, value) in [
            (IrConst::I8(-1), -1i64),
            (IrConst::I16(0x1b), 0x1b),
            (IrConst::I32(i32::MIN), i64::from(i32::MIN)),
            (IrConst::I64(i64::MAX), i64::MAX),
            (IrConst::I128(255), 255),
            (IrConst::I128(i128::from(i64::MIN)), i64::MIN),
            (IrConst::Zero, 0),
        ] {
            assert_eq!(immediate_operand(&Operand::Const(constant)), value);
        }
    }

    #[test]
    #[should_panic(expected = "not an integer constant")]
    fn a_value_of_the_running_program_is_no_immediate() {
        let _ = immediate_operand(&Operand::Value(Value(7)));
    }

    #[test]
    #[should_panic(expected = "not an integer constant")]
    fn a_floating_point_constant_is_no_immediate() {
        let _ = immediate_operand(&Operand::Const(IrConst::F64(1.0)));
    }

    #[test]
    #[should_panic(expected = "not an integer constant")]
    fn a_constant_past_64_bits_is_no_immediate() {
        let _ = immediate_operand(&Operand::Const(IrConst::I128(i128::from(i64::MAX) + 1)));
    }
}

/// Is `predicate` one the legacy `cmpps`/`cmppd` cannot say?
///
/// The SSE encodings carry three bits of predicate (SDM vol. 2A, CMPPS,
/// table 3-1: EQ, LT, LE, UNORD, NEQ, NLT, NLE, ORD) and ignore the rest;
/// the VEX encodings carry five (table 3-2 adds the 24 from EQ_UQ = 8 to
/// TRUE_US = 31). A 128-bit compare with one of the 24 therefore has to be
/// written as `vcmpps`/`vcmppd`: as `cmppd $13` it is `cmppd $5`, GE turned
/// into NLT, which differs exactly where a program asks for an ordered
/// compare -- on a NaN. Both backends ask here, so the rule is stated once.
#[must_use]
pub(crate) fn compare_predicate_is_vex_only(
    op: &crate::ir::reexports::IntrinsicOp,
    predicate: i64,
) -> bool {
    use crate::ir::reexports::IntrinsicOp::{CmpPd128, CmpPs128};
    matches!(op, CmpPs128 | CmpPd128) && !(0..8).contains(&predicate)
}

#[cfg(test)]
mod compare_predicate_tests {
    use super::compare_predicate_is_vex_only;
    use crate::ir::reexports::IntrinsicOp;

    #[test]
    fn the_sse_compares_have_eight_predicates() {
        for op in [IntrinsicOp::CmpPs128, IntrinsicOp::CmpPd128] {
            for predicate in 0..8 {
                assert!(
                    !compare_predicate_is_vex_only(&op, predicate),
                    "{op:?} {predicate}"
                );
            }
            for predicate in (8..32).chain([-1, 255]) {
                assert!(
                    compare_predicate_is_vex_only(&op, predicate),
                    "{op:?} {predicate}"
                );
            }
        }
    }

    /// A shuffle shares the emitter and takes all eight bits in either encoding.
    #[test]
    fn other_immediates_are_not_predicates() {
        for op in [IntrinsicOp::ShufPs128, IntrinsicOp::ShufPd128] {
            for immediate in [0, 7, 8, 0x4e, 255] {
                assert!(
                    !compare_predicate_is_vex_only(&op, immediate),
                    "{op:?} {immediate}"
                );
            }
        }
    }
}

/// Mnemonic of the 256-to-128-bit integer lane extract. `vextracti128` is
/// AVX2; its AVX1 twin `vextractf128` moves the same 128 bits with the same
/// uops, so the AVX1 build uses it.
pub(crate) fn vextract128_name(avx2: bool) -> &'static str {
    if avx2 { "vextracti128" } else { "vextractf128" }
}

/// Element width of an AVX1 splat.  A closed set: the replication sequence
/// is total over it, so no width needs a runtime check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SplatLane {
    B1,
    B2,
    B4,
    B8,
}

impl SplatLane {
    /// Width in bytes.
    pub(crate) fn bytes(self) -> u8 {
        match self {
            SplatLane::B1 => 1,
            SplatLane::B2 => 2,
            SplatLane::B4 => 4,
            SplatLane::B8 => 8,
        }
    }
}

/// AVX1 replication of the scalar staged in the low `lane_bytes` of `%x` (a
/// VEX.128 register) across all of `%x`, then the low half copied into the high
/// half of `%y` (`y` names the same register as the ymm). Only AVX1 mnemonics:
/// `vpbroadcast*` is AVX2. Returns the instruction lines, without staging.
pub(crate) fn avx1_splat_xmm_lines(lane: SplatLane, x: &str, y: &str) -> Vec<String> {
    let mut lines = Vec::with_capacity(4);
    match lane {
        SplatLane::B1 => {
            lines.push(format!("    vpunpcklbw %{x}, %{x}, %{x}"));
            lines.push(format!("    vpshuflw $0, %{x}, %{x}"));
            lines.push(format!("    vpshufd $0, %{x}, %{x}"));
        }
        SplatLane::B2 => {
            lines.push(format!("    vpshuflw $0, %{x}, %{x}"));
            lines.push(format!("    vpshufd $0, %{x}, %{x}"));
        }
        SplatLane::B4 => lines.push(format!("    vpshufd $0, %{x}, %{x}")),
        SplatLane::B8 => lines.push(format!("    vpunpcklqdq %{x}, %{x}, %{x}")),
    }
    lines.push(format!("    vinsertf128 $1, %{x}, %{y}, %{y}"));
    lines
}

// ── The finished text, line by line ──────────────────────────────────────────
//
// What the passes over the final assembly of either x86 backend agree on
// (`peephole::passes::vex_promote`, `x86_vzeroupper`): where a function
// begins, what a label is, what an instruction is, and which word of a line
// is the mnemonic.

/// The line that begins a function (or any other object with a global name):
/// a label that is not an assembler-local `.L` one.
pub(crate) fn is_function_label(line: &str) -> bool {
    let t = line.trim_ascii_end();
    if !t.ends_with(':') || t.starts_with(".L") || t.starts_with(' ') || t.starts_with('\t') {
        return false;
    }
    let name = &t[..t.len() - 1];
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$' || b == b'@')
}

/// Instruction line? (not a label, directive, comment, or blank).
pub(crate) fn is_insn_line(t: &str) -> bool {
    !t.is_empty() && !t.starts_with('.') && !t.ends_with(':') && !t.starts_with('#')
}

/// A label line (`foo:` / `.LBB2:`) → its name, else `None`.
pub(crate) fn label_name(l: &str) -> Option<&str> {
    let t = l.trim_ascii_end();
    if !t.ends_with(':') || t.is_empty() || t.contains(' ') || t.contains('\t') {
        return None;
    }
    Some(&t[..t.len() - 1])
}

/// Decode the compiler's AT&T control-transfer spelling without changing the
/// original instruction. Prefixes can be stacked and separated by tabs; both
/// observer classification and CFG successors must use the same opcode.
pub(crate) fn control_instruction(text: &str) -> (&str, &str) {
    let mut text = text.trim_ascii();
    loop {
        let (mn, operands) = text
            .split_once(|c: char| c.is_ascii_whitespace())
            .unwrap_or((text, ""));
        if !matches!(
            mn,
            "bnd"
                | "notrack"
                | "lock"
                | "rep"
                | "repe"
                | "repz"
                | "repne"
                | "repnz"
                | "cs"
                | "ds"
                | "es"
                | "fs"
                | "gs"
                | "ss"
                | "cs:"
                | "ds:"
                | "es:"
                | "fs:"
                | "gs:"
                | "ss:"
                | "data16"
                | "data32"
                | "addr16"
                | "addr32"
                | "addr64"
                | "rex"
                | "rex64"
        ) {
            return (mn, operands.trim_ascii());
        }
        text = operands.trim_ascii_start();
    }
}

/// Split an AT&T operand list at top-level commas (parentheses of a memory
/// operand are never split).
pub(crate) fn split_operands(s: &str) -> Vec<&str> {
    let mut out = Vec::with_capacity(3);
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b',' if depth == 0 => {
                out.push(s[start..i].trim_ascii());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = s[start..].trim_ascii();
    if !last.is_empty() {
        out.push(last);
    }
    out
}
