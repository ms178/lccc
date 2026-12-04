pub(crate) mod asm_constraints;
pub(crate) mod asm_scan;
pub(crate) mod asm_template;
pub(crate) mod avx_test;
pub(crate) mod avx_widen;
// Public: the standalone driver binaries must use the same best-effort CLI
// text policy as the library. Re-exported as `lccc::cli_output` in lib.rs.
pub mod cli_output;
pub(crate) mod const_arith;
pub(crate) mod const_eval;
pub(crate) mod cpu_is_table;
pub(crate) mod cpu_probe;
pub(crate) mod decimal;
pub(crate) mod declaration_use;
pub(crate) mod diagnostic_pragma;
pub(crate) mod dialect;
pub(crate) mod encoding;
pub(crate) mod error;
pub(crate) mod forwarding;
pub(crate) mod fp_contract;
pub(crate) mod fx_hash;
pub(crate) mod half_float;
pub(crate) mod hex_float;
pub(crate) mod host_time;
pub(crate) mod inline_vec;
pub(crate) mod long_double;
pub(crate) mod qualifiers;
pub(crate) mod source;
pub(crate) mod succ_set;
pub(crate) mod symbol_table;
pub(crate) mod sysv_classify;
pub(crate) mod temp_files;
pub(crate) mod tls;
pub(crate) mod type_builder;
pub(crate) mod types;
pub(crate) mod x86_builtin_availability;
pub(crate) mod x86_builtin_types;
#[cfg(test)]
mod x86_builtin_types_tests;
pub(crate) mod x86_features;

pub(crate) mod pass_policy;
pub(crate) mod path_map;
