//! Does the address of a local stack object leave the instructions that
//! access the object?
//!
//! A sibling call tears the frame down and then jumps: the callee runs on
//! the stack that held this function's locals.  That is observable in
//! exactly one way -- somebody still holds the address of a local and reads
//! or writes through it once the frame is gone: the callee received it,
//! or it was stored where the callee (or anyone after it) can find it.  The
//! conversion was therefore refused for every function with a *used* local,
//! which is safe and far too much: a parameter the function only reads, a
//! local it only assigns and loads, a vector that the lowering parks in a
//! stack object between two operations -- none of them has an address that
//! goes anywhere, and GCC and Clang emit `jmp callee` for all of them.
//!
//! [`local_address_escapes`] is the exact question.  It is `false` only
//! when every mention of every local object (and of every address derived
//! from one by `GetElementPtr`) is an access *through* the address:
//!
//! * the pointer of a `Load` or a `Store`, the two ends of a `Memcpy`;
//! * the base of a `GetElementPtr` (the result is tracked like the base);
//! * in an intrinsic, the memory destination (`dest_ptr`), the base of a
//!   `VecLoad*`/`VecStore*` access, or a vector operand that the emitters
//!   read through its address (`pointer_vector_arg_width`).
//!
//! * in a call, the buffer of a result that comes back in registers
//!   (`result_buffer_is_no_argument`): the caller writes it after the call.
//!
//! Every other mention is an escape, by default and without a list: an
//! argument of a call, the value a store writes, a `Copy`/`Cast`/`Select`/
//! `BinOp`/`Cmp` operand, a scalar operand of an intrinsic, an inline-asm
//! operand, a `va_list` operation, a terminator.  Some of those are harmless
//! (`&x == p` tells nobody where `x` is); none of them is worth the proof.
//!
//! The predicate reads the IR that code generation receives (after phi
//! elimination, so a pointer that flows through a join is a `Copy` and an
//! escape).  It is shared by the three backends that convert sibling calls
//! and by their frame planners, through `generation::sibcall_function_use_counts`.

use crate::common::fx_hash::FxHashSet;
use crate::ir::reexports::{Instruction, IrFunction, Operand};

/// Whether the address of some local stack object of `func` may be held by
/// anything other than the instructions that access the object directly.
///
/// `caller_owned(id)` names the allocas whose storage is not in this
/// function's frame (an incoming memory-class parameter lives in the
/// caller's argument area and stays valid after our epilogue): their
/// address may go anywhere.
pub(crate) fn local_address_escapes(func: &IrFunction, caller_owned: impl Fn(u32) -> bool) -> bool {
    let mut tracked: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Alloca { dest, .. } = inst {
                if !caller_owned(dest.0) {
                    tracked.insert(dest.0);
                }
            }
        }
    }
    if tracked.is_empty() {
        return false;
    }
    // Addresses derived from a local by constant or variable offsets point
    // into the same object.  A definition dominates its uses but need not
    // precede them in block order, hence the fixpoint.
    loop {
        let before = tracked.len();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let Instruction::GetElementPtr { dest, base, .. } = inst {
                    if tracked.contains(&base.0) {
                        tracked.insert(dest.0);
                    }
                }
            }
        }
        if tracked.len() == before {
            break;
        }
    }
    let is_tracked = |op: &Operand| matches!(op, Operand::Value(v) if tracked.contains(&v.0));
    for block in &func.blocks {
        for inst in &block.instructions {
            let escapes = match inst {
                Instruction::Alloca { .. }
                | Instruction::Load { .. }
                | Instruction::Memcpy { .. } => false,
                Instruction::Store { val, .. } => is_tracked(val),
                Instruction::GetElementPtr { offset, .. } => is_tracked(offset),
                Instruction::Intrinsic { op, args, .. } => {
                    args.iter().enumerate().any(|(index, arg)| {
                        is_tracked(arg) && !intrinsic_arg_is_memory_operand(*op, index)
                    })
                }
                Instruction::Call { info, .. } => {
                    let buffer = usize::from(result_buffer_is_no_argument(info));
                    info.args.iter().skip(buffer).any(is_tracked)
                }
                Instruction::CallIndirect { func_ptr, info } => {
                    let buffer = usize::from(result_buffer_is_no_argument(info));
                    is_tracked(func_ptr) || info.args.iter().skip(buffer).any(is_tracked)
                }
                _ => {
                    let mut found = false;
                    inst.for_each_used_value(|id| found |= tracked.contains(&id));
                    found
                }
            };
            if escapes {
                return true;
            }
        }
        let mut found = false;
        block
            .terminator
            .for_each_used_value(|id| found |= tracked.contains(&id));
        if found {
            return true;
        }
    }
    false
}

/// Whether argument 0 of the call is the buffer of a result that comes back
/// in registers: a `%ymm0`/`%zmm0` vector (`hidden_vector_return_bytes`), an
/// AAPCS64 HFA or a RISC-V float struct (`hidden_fp_agg_return`).  The IR
/// keeps the hidden-pointer shape for such a result and no ABI passes the
/// pointer: the CALLER stores the result registers through it when the call
/// has returned.  That is an access by this function, not an address in the
/// callee's hands.
fn result_buffer_is_no_argument(info: &crate::ir::reexports::CallInfo) -> bool {
    !info.args.is_empty()
        && (crate::backend::call_abi::hidden_vector_return_bytes(
            info.is_sret,
            &info.ret_eightbyte_classes,
        )
        .is_some()
            || crate::backend::call_abi::hidden_fp_agg_return(
                info.is_sret,
                info.struct_arg_fp_agg_classes.first().copied().flatten(),
            )
            .is_some())
}

/// Whether argument `index` of intrinsic `op` is an address the emitters only
/// ever access memory through: the base of a `VecLoad*`/`VecStore*` access
/// (the slot before the byte-index operand, `vec_mem_offset_arg_index`), or a
/// vector operand in its memory form (`pointer_vector_arg_width`).  A scalar
/// operand is data: a pointer there is the pointer's VALUE going somewhere.
fn intrinsic_arg_is_memory_operand(op: crate::ir::intrinsics::IntrinsicOp, index: usize) -> bool {
    op.vec_mem_offset_arg_index() == Some(index + 1)
        || crate::passes::vector_temp_promotion::pointer_vector_arg_width(op, index).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::{AddressSpace, IrType};
    use crate::ir::intrinsics::IntrinsicOp;
    use crate::ir::reexports::{BasicBlock, BlockId, CallInfo, IrConst, Terminator, Value};

    fn alloca(id: u32, size: usize) -> Instruction {
        Instruction::Alloca {
            dest: Value(id),
            ty: IrType::Ptr,
            size,
            align: size.min(16),
            volatile: false,
            semantic_volatile: false,
        }
    }

    fn val(id: u32) -> Operand {
        Operand::Value(Value(id))
    }

    fn zero() -> Operand {
        Operand::Const(IrConst::I64(0))
    }

    fn load(dest: u32, ptr: u32) -> Instruction {
        Instruction::Load {
            dest: Value(dest),
            ptr: Value(ptr),
            ty: IrType::I32,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn store(v: Operand, ptr: u32) -> Instruction {
        Instruction::Store {
            val: v,
            ptr: Value(ptr),
            ty: IrType::I64,
            seg_override: AddressSpace::Default,
            volatile: false,
        }
    }

    fn gep(dest: u32, base: u32, offset: Operand) -> Instruction {
        Instruction::GetElementPtr {
            dest: Value(dest),
            base: Value(base),
            offset,
            ty: IrType::I32,
        }
    }

    fn call(args: Vec<Operand>) -> Instruction {
        let n = args.len();
        Instruction::Call {
            func: "g".to_string(),
            info: CallInfo {
                args,
                arg_types: vec![IrType::Ptr; n],
                return_type: IrType::Void,
                num_fixed_args: n,
                struct_arg_sizes: vec![None; n],
                ..CallInfo::default()
            },
        }
    }

    fn function(blocks: Vec<(Vec<Instruction>, Terminator)>) -> IrFunction {
        let mut f = IrFunction::new("t".to_string(), IrType::Void, vec![], false);
        f.blocks = blocks
            .into_iter()
            .enumerate()
            .map(|(i, (instructions, terminator))| BasicBlock {
                label: BlockId(i as u32),
                instructions,
                terminator,
                source_spans: Vec::new(),
                source_inline_ids: Vec::new(),
            })
            .collect();
        f
    }

    fn escapes(instructions: Vec<Instruction>) -> bool {
        local_address_escapes(
            &function(vec![(instructions, Terminator::Return(None))]),
            |_| false,
        )
    }

    #[test]
    fn a_function_without_locals_has_nothing_to_escape() {
        assert!(!escapes(vec![call(vec![val(7)])]));
    }

    #[test]
    fn loads_stores_and_copies_through_the_address_are_accesses() {
        assert!(!escapes(vec![
            alloca(0, 8),
            alloca(1, 8),
            store(val(9), 0),
            load(2, 0),
            Instruction::Memcpy {
                dest: Value(1),
                src: Value(0),
                size: 8,
            },
            call(vec![val(2)]),
        ]));
    }

    #[test]
    fn an_address_derived_by_gep_is_the_same_object() {
        // t[1] = x; y = t[1]: accesses.
        assert!(!escapes(vec![
            alloca(0, 16),
            gep(1, 0, Operand::Const(IrConst::I64(8))),
            store(val(9), 1),
            load(2, 1),
        ]));
        // g(&t[1]): the derived address goes to the callee.
        assert!(escapes(vec![
            alloca(0, 16),
            gep(1, 0, Operand::Const(IrConst::I64(8))),
            call(vec![val(1)]),
        ]));
        // A chain of derivations, defined after its use in block order.
        let f = function(vec![
            (vec![alloca(0, 16)], Terminator::Branch(BlockId(2))),
            (vec![call(vec![val(2)])], Terminator::Return(None)),
            (
                vec![gep(1, 0, zero()), gep(2, 1, val(9))],
                Terminator::Branch(BlockId(1)),
            ),
        ]);
        assert!(local_address_escapes(&f, |_| false));
        // The address as an OFFSET is the pointer's value used as a number.
        assert!(escapes(vec![alloca(0, 16), gep(1, 5, val(0))]));
    }

    #[test]
    fn every_other_mention_is_an_escape() {
        // An argument of a call.
        assert!(escapes(vec![alloca(0, 8), call(vec![val(0)])]));
        // The value a store writes (`*p = &x`, `global = &x`).
        assert!(escapes(vec![alloca(0, 8), store(val(0), 5)]));
        assert!(escapes(vec![alloca(0, 8), alloca(1, 8), store(val(0), 1)]));
        // A copy (which is what a pointer phi becomes) and a cast.
        assert!(escapes(vec![
            alloca(0, 8),
            Instruction::Copy {
                dest: Value(1),
                src: val(0),
            },
        ]));
        assert!(escapes(vec![
            alloca(0, 8),
            Instruction::Cast {
                dest: Value(1),
                src: val(0),
                from_ty: IrType::Ptr,
                to_ty: IrType::I64,
            },
        ]));
        // The callee of an indirect call.
        assert!(escapes(vec![
            alloca(0, 8),
            Instruction::CallIndirect {
                func_ptr: val(0),
                info: CallInfo::default(),
            },
        ]));
        // A returned address.
        assert!(local_address_escapes(
            &function(vec![(vec![alloca(0, 8)], Terminator::Return(Some(val(0))))]),
            |_| false
        ));
    }

    #[test]
    fn vector_accesses_through_the_address_are_accesses() {
        // `VecLoad(a, 0)` and `VecStore(a) <- v`: the shapes a vector local
        // and a vector parameter are read and written by.
        assert!(!escapes(vec![
            alloca(0, 16),
            Instruction::Intrinsic {
                dest: None,
                op: IntrinsicOp::VecStoreF32x4,
                dest_ptr: Some(Value(0)),
                args: vec![val(9), val(0), zero()],
            },
            Instruction::Intrinsic {
                dest: Some(Value(1)),
                op: IntrinsicOp::VecLoadF32x4,
                dest_ptr: None,
                args: vec![val(0), zero()],
            },
        ]));
        // The address as the VALUE a vector store writes is not an access.
        assert!(escapes(vec![
            alloca(0, 16),
            Instruction::Intrinsic {
                dest: None,
                op: IntrinsicOp::VecStoreF32x4,
                dest_ptr: Some(Value(5)),
                args: vec![val(0), val(5), zero()],
            },
        ]));
        // ... nor as the byte index of a load.
        assert!(escapes(vec![
            alloca(0, 16),
            Instruction::Intrinsic {
                dest: Some(Value(1)),
                op: IntrinsicOp::VecLoadF32x4,
                dest_ptr: None,
                args: vec![val(5), val(0)],
            },
        ]));
    }

    /// The buffer of a result that comes back in registers is argument 0 in
    /// the IR and no argument in any ABI: the caller stores the registers
    /// through it after the call.  A memory-class result buffer IS passed.
    #[test]
    fn the_buffer_of_a_register_result_is_no_argument() {
        use crate::common::types::EightbyteClass;
        let result_call = |ret_classes: Vec<EightbyteClass>, args: Vec<Operand>| {
            let n = args.len();
            Instruction::Call {
                func: "h".to_string(),
                info: CallInfo {
                    args,
                    arg_types: vec![IrType::Ptr; n],
                    return_type: IrType::Ptr,
                    num_fixed_args: n,
                    struct_arg_sizes: vec![None; n],
                    is_sret: true,
                    ret_eightbyte_classes: ret_classes,
                    ..CallInfo::default()
                },
            }
        };
        let ymm = vec![
            EightbyteClass::Sse,
            EightbyteClass::SseUp,
            EightbyteClass::SseUp,
            EightbyteClass::SseUp,
        ];
        // `%ymm0` result: the buffer is written by this function.
        assert!(!escapes(vec![
            alloca(0, 32),
            result_call(ymm.clone(), vec![val(0), val(9)])
        ]));
        // The same local as a REAL argument of that call escapes.
        assert!(escapes(vec![
            alloca(0, 32),
            alloca(1, 32),
            result_call(ymm, vec![val(1), val(0)]),
        ]));
        // A memory-class result: the callee receives the pointer.
        assert!(escapes(vec![
            alloca(0, 32),
            result_call(Vec::new(), vec![val(0), val(9)])
        ]));
    }

    #[test]
    fn caller_owned_storage_may_go_anywhere() {
        let f = function(vec![(
            vec![alloca(0, 64), call(vec![val(0)])],
            Terminator::Return(None),
        )]);
        assert!(local_address_escapes(&f, |_| false));
        assert!(!local_address_escapes(&f, |id| id == 0));
    }
}
