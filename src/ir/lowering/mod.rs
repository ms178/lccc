mod aggregate_abi;
mod array_init_plan;
mod atomic_access;
pub(crate) mod complex;
pub(crate) mod const_eval;
mod const_eval_global_addr;
mod const_eval_init_size;
mod const_object_images;
pub(crate) mod definitions;
pub(crate) mod expr;
pub(crate) mod expr_access;
pub(crate) mod expr_assign;
pub(crate) mod expr_atomics;
pub(crate) mod expr_builtins;
mod expr_builtins_c2y;
mod expr_builtins_fpclass;
mod expr_builtins_gcc16;
mod expr_builtins_gcc17;
mod expr_builtins_intrin;
mod expr_builtins_lcccsimd;
mod object_size;
mod object_size_dynamic;
// The x86 backend's SIMD tests resolve mnemonics through the front end's own
// table rather than hard-coding a second copy, so a rename in the lowering
// table fails the test instead of silently testing a stale spelling.  That
// needs exactly these two items, so exactly these two are re-exported: the
// module itself stays private, and `lower_lccc_simd` (the only other
// `pub(super)` item) stays unreachable from outside.
pub(crate) use expr_builtins_lcccsimd::{LcccSimdClass, lccc_simd_lookup};
mod expr_builtins_overflow;
pub(crate) mod expr_calls;
pub(crate) mod expr_ops;
mod expr_sizeof;
pub(crate) mod expr_types;
mod ext_vector_abi;
mod func_lowering;
pub(crate) mod func_state;
mod global_decl;
pub(crate) mod global_init;
pub(crate) mod global_init_bytes;
pub(crate) mod global_init_compound;
mod global_init_compound_ptrs;
mod global_init_compound_struct;
pub(crate) mod global_init_helpers;
mod half_float;
mod init_canon;
pub(crate) mod lower;
pub(crate) mod lvalue;
mod nested_functions;
mod pointer_analysis;
mod ref_collection;
mod seg_copy;
pub(crate) mod stmt;
mod stmt_asm;
mod stmt_control_flow;
mod stmt_init;
mod stmt_return;
mod stmt_switch;
mod string_init;
mod struct_init;
pub(crate) mod structs;
mod target_clones;
pub(crate) mod trapv;
pub(crate) mod types;
mod types_ctype;
mod types_seed;
pub(crate) mod ubsan;
mod vector_array_init;
mod vector_simd;
mod vm_layout;
mod x86_asm_registers;

pub(crate) use lower::Lowerer;
