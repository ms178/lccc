//! Data structure definitions shared across the lowering module.
//!
//! Contains the core types that multiple lowering sub-modules reference:
//! variable metadata (VarInfo/LocalInfo/GlobalInfo), declaration analysis
//! (DeclAnalysis), lvalue representation, switch context, function signature
//! metadata, and typedef helpers.

use std::collections::BTreeMap;

use crate::common::fx_hash::FxHashMap;
use crate::common::types::{AddressSpace, CType, IrType, RcLayout, SsoMode};
use crate::frontend::parser::ast::Declaration;
use crate::ir::reexports::{BlockId, GlobalInit, IrConst, IrParam, Value};

/// Type metadata shared between local and global variables.
///
/// Both `LocalInfo` and `GlobalInfo` embed this struct via `Deref`, so field
/// access like `info.ty` or `info.is_array` works transparently on either type.
/// The `Lowerer::lookup_var_info()` helper returns `&VarInfo` for cases that
/// only need these shared fields, eliminating the duplicated locals-then-globals
/// lookup pattern.
#[derive(Debug, Clone)]
pub(super) struct VarInfo {
    /// The IR type of the variable (I8 for char, I32 for int, I64 for long, Ptr for pointers).
    pub ty: IrType,
    /// Element size for arrays (used for pointer arithmetic on subscript).
    /// For non-arrays this is 0.
    pub elem_size: usize,
    /// Whether this is an array (the alloca IS the base address, not a pointer to one).
    pub is_array: bool,
    /// For pointers and arrays, the type of the pointed-to/element type.
    /// Used for correct loads through pointer dereference and subscript.
    pub pointee_type: Option<IrType>,
    /// If this is a struct/union variable, its layout for member access.
    /// Uses Rc for cheap cloning (struct layouts are shared, never mutated after creation).
    pub struct_layout: Option<RcLayout>,
    /// Whether this variable is a struct (not a pointer to struct).
    pub is_struct: bool,
    /// For multi-dimensional arrays: stride (in bytes) per dimension level.
    /// E.g., for int a[2][3][4], strides = [48, 16, 4] (row_size, inner_row, elem).
    /// Empty for non-arrays or 1D arrays (use elem_size instead).
    pub array_dim_strides: Vec<usize>,
    /// Full C type for precise multi-level pointer type resolution.
    pub c_type: Option<CType>,
    /// Whether this is a pointer-to-function-pointer (e.g., int (**fpp)(int, int)).
    /// Distinguished from direct function pointers despite similar CType representation.
    pub is_ptr_to_func_ptr: bool,
    /// Address space qualifier on the variable itself (not on a pointer type).
    /// E.g., `extern struct pcpu_hot __seg_gs const_pcpu_hot` has SegGs.
    /// Used to emit %gs:/%fs: segment prefixes on member access loads/stores.
    pub address_space: AddressSpace,
    /// Explicit alignment from _Alignas or __attribute__((aligned(N))) on the
    /// variable declaration. When set, _Alignof(var) returns this value (or the
    /// natural type alignment, whichever is larger) per C11 6.2.8p3.
    pub explicit_alignment: Option<usize>,
    /// The declared type's own alignment when the declaration's type
    /// specifier is a typedef carrying `__attribute__((aligned(N)))`: that
    /// REPLACES the natural alignment (it may lower it), so `_Alignof(var)`
    /// reports it — GCC's `DECL_ALIGN` (`typedef double D4 aligned(4); D4 x;`
    /// → `_Alignof(x)` 4). The object itself is still allocated at the
    /// stricter of this and the natural alignment (harmless over-alignment).
    pub type_align: Option<usize>,
    /// Whether the declared type's base specifier is `const` (see
    /// `common::qualifiers`); `_Generic` reads it since `CType` carries no
    /// qualifiers.
    pub base_const: bool,
}

/// Information about a local variable stored in an alloca.
/// Derefs to `VarInfo` for shared field access.
#[derive(Debug, Clone)]
pub(super) struct LocalInfo {
    /// Shared type metadata (ty, elem_size, is_array, pointee_type, etc.)
    pub var: VarInfo,
    /// The Value (alloca) holding the address of this local.
    pub alloca: Value,
    /// The total allocation size of this variable (for sizeof).
    pub alloc_size: usize,
    /// Whether this variable has _Bool type (needs value clamping to 0/1).
    pub is_bool: bool,
    /// For static local variables: the mangled global name. When set, accesses should
    /// emit a fresh GlobalAddr instruction instead of using `alloca`, because the
    /// declaration may be in an unreachable basic block (skipped by goto/switch).
    pub static_global_name: Option<String>,
    /// For VLA function parameters: runtime stride Values per dimension level.
    /// Parallel to `array_dim_strides`. When `Some(value)`, use the runtime Value
    /// instead of the compile-time stride. This supports parameters like
    /// `int m[rows][cols]` where `cols` is a runtime variable.
    pub vla_strides: Vec<Option<Value>>,
    /// For VLA local variables: the runtime Value holding sizeof(this_variable).
    /// Used when sizeof is applied to a VLA local variable.
    pub vla_size: Option<Value>,
    /// For register variables with __asm__("regname"): the specific register name.
    /// Used to rewrite inline asm "r" constraints to specific register constraints.
    pub asm_register: Option<String>,
    /// Whether this register variable has been "initialized" -- either by a declaration
    /// initializer (e.g., `register long x8 __asm__("x8") = n;`) or by being used as an
    /// inline asm output operand. When true, reads come from the alloca; when false,
    /// reads emit inline asm to sample the physical hardware register.
    pub asm_register_has_init: bool,
    /// __attribute__((cleanup(func))): cleanup function to call with &var when scope exits.
    /// The function is called as func(&var) with a pointer to the variable.
    pub cleanup_fn: Option<String>,
    /// Whether the declared base type was `volatile`-qualified (see
    /// DeclAnalysis::base_type_volatile).  For scalar/array locals the
    /// variable's own accesses are volatile; for pointer locals the pointee
    /// accesses are (when the pointee is not itself a pointer).
    pub base_type_volatile: bool,
    /// Whether the variable object itself is volatile (`int *volatile p`).
    /// See `object_access_is_volatile`.
    pub object_volatile: bool,
    /// Pointed-to signature when this binding is a function pointer whose
    /// declarator spelled the parameter list (`int (*fp)(void *, long)`,
    /// function-typedef parameters).  It lives on the binding itself so it
    /// follows C identifier scoping exactly: an inner declaration, a later
    /// function, or a block-scope `extern` of the same name can never observe
    /// a stale signature.  (A former function-global name-keyed side table
    /// leaked `void (*xCallback)(void *, i64, int)` from
    /// `sqlite3_memory_alarm` into `sqlite3_exec`'s typedef-declared
    /// `xCallback`, truncating its `char **` argument to 32 bits.)  `None`
    /// means "derive from `c_type`".
    pub fptr_sig: Option<Box<FuncSig>>,
}

impl std::ops::Deref for LocalInfo {
    type Target = VarInfo;
    fn deref(&self) -> &VarInfo {
        &self.var
    }
}

impl std::ops::DerefMut for LocalInfo {
    fn deref_mut(&mut self) -> &mut VarInfo {
        &mut self.var
    }
}

/// Information about a global variable tracked by the lowerer.
/// Derefs to `VarInfo` for shared field access.
#[derive(Debug, Clone)]
pub(super) struct GlobalInfo {
    /// Shared type metadata (ty, elem_size, is_array, pointee_type, etc.)
    pub var: VarInfo,
    /// For global register variables declared with `register <type> <name> __asm__("reg")`.
    /// When set, no storage is emitted; reads/writes map directly to the named register.
    pub asm_register: Option<String>,
    /// Whether the declared base type was `volatile`-qualified (see
    /// DeclAnalysis::base_type_volatile).  `volatile` globals (jiffies, MMIO
    /// descriptors) must perform every load and store.
    pub base_type_volatile: bool,
    /// Whether the object itself is volatile (see `LocalInfo::object_volatile`).
    pub object_volatile: bool,
}

impl std::ops::Deref for GlobalInfo {
    type Target = VarInfo;
    fn deref(&self) -> &VarInfo {
        &self.var
    }
}

impl std::ops::DerefMut for GlobalInfo {
    fn deref_mut(&mut self) -> &mut VarInfo {
        &mut self.var
    }
}

/// Pre-computed declaration analysis shared between `lower_local_decl` and
/// `lower_global_decl`. Extracts the common type analysis (base type, array info,
/// pointer info, struct layout, etc.) that both paths need, eliminating the
/// ~80 lines of duplicated computation.
#[derive(Debug)]
pub(super) struct DeclAnalysis {
    /// The base IR type from the type specifier (before pointer/array derivation).
    pub base_ty: IrType,
    /// The final variable IR type (Ptr for pointers/arrays-of-pointers, else base_ty).
    pub var_ty: IrType,
    /// Total allocation size in bytes.
    pub alloc_size: usize,
    /// Element size for arrays (stride for indexing).
    pub elem_size: usize,
    /// Whether this declaration is an array.
    pub is_array: bool,
    /// Whether this declaration is a pointer.
    pub is_pointer: bool,
    /// Per-dimension strides for multi-dimensional arrays.
    pub array_dim_strides: Vec<usize>,
    /// Whether this is an array of pointers (int *arr[N]).
    pub is_array_of_pointers: bool,
    /// Whether this is an array of function pointers.
    pub is_array_of_func_ptrs: bool,
    /// Struct/union layout (for struct variables or pointer-to-struct).
    /// Uses Rc for cheap cloning.
    pub struct_layout: Option<RcLayout>,
    /// Whether this is a direct struct variable (not pointer-to or array-of).
    pub is_struct: bool,
    /// Actual allocation size (uses struct layout size for non-array structs).
    pub actual_alloc_size: usize,
    /// Pointee type for pointer/array types.
    pub pointee_type: Option<IrType>,
    /// Full C type for multi-level pointer resolution.
    pub c_type: Option<CType>,

    /// Whether the declared BASE type carries a C `volatile` qualifier
    /// (e.g. `volatile int x`, `volatile int *p`, `volatile T a[N]`).
    /// Governs access volatility: for scalar/array declarations the object
    /// accesses are volatile; for pointer declarations the POINTEE accesses
    /// (deref) are volatile when exactly one pointer level was added.
    pub base_type_volatile: bool,
    /// Whether the declared base type is `const`, directly or through a
    /// typedef or `typeof` (see `common::qualifiers`).
    pub base_type_const: bool,
    /// Whether the object itself is volatile: the qualifier after the
    /// declarator's last `*`, or the specifier's when nothing is derived.
    pub object_volatile: bool,
    /// Whether this is a _Bool variable (not pointer or array of _Bool).
    pub is_bool: bool,
    /// The element IR type for arrays (accounts for typedef'd arrays).
    pub elem_ir_ty: IrType,
    /// Whether this is a pointer-to-function-pointer (e.g., int (**fpp)(int, int)).
    /// Distinguished from direct function pointers despite similar CType representation.
    pub is_ptr_to_func_ptr: bool,
}

impl DeclAnalysis {
    /// Static initialized structs can occupy more than `sizeof(T)` when a GNU
    /// flexible-array member is initialized. Use the emitted image size for
    /// the ELF object while retaining the C type's size for `sizeof`.
    pub fn initialized_static_size(&self, init: &GlobalInit) -> usize {
        match init {
            GlobalInit::Array(vals) if self.is_struct && vals.len() > self.actual_alloc_size => {
                vals.len()
            }
            GlobalInit::Compound(_) if self.is_struct => {
                init.emitted_byte_size().max(self.actual_alloc_size)
            }
            _ => self.actual_alloc_size,
        }
    }

    /// Apply a resolved vector CType to this declaration analysis. The caller
    /// preserves the distinction between byte-sized `vector_size` and padded,
    /// explicit-lane-count `ext_vector_type` before reaching this method.
    pub fn apply_vector_ctype(&mut self, vector_ctype: CType) {
        let total_size = vector_ctype.size();
        self.c_type = Some(vector_ctype);
        // Vectors are aggregates (like structs): passed by pointer, allocated as a blob.
        self.actual_alloc_size = total_size;
        self.alloc_size = total_size;
        self.var_ty = IrType::Ptr;
        // base_ty stays as the element type; elementwise lowering consults c_type.
    }

    /// Apply a declaration's vector attribute when the base type has not
    /// already been wrapped by the type-specifier/typedef path.
    #[allow(dead_code)]
    pub fn apply_decl_vector_type(&mut self, decl: &Declaration) {
        let Some(element) = self.c_type.clone() else {
            return;
        };
        if element.is_vector() {
            return;
        }
        if let Some(vector_ctype) = decl.resolve_vector_ctype(element) {
            self.apply_vector_ctype(vector_ctype);
        }
    }
}

impl super::lower::Lowerer {
    /// Resolve declaration-level `vector_size` (constant or deferred `vector_size_expr`)
    /// or `ext_vector_type` in lowering context so typedef/variable vector attributes
    /// whose size depends on shadowed local typedefs or structs match sema.
    pub(super) fn resolve_decl_vector_ctype(
        &self,
        decl: &Declaration,
        element: CType,
    ) -> Option<CType> {
        if let Some(ctype) = decl.resolve_vector_ctype(element.clone()) {
            return Some(ctype);
        }
        decl.vector_size_expr
            .as_deref()
            .and_then(|e| self.eval_const_expr(e))
            .and_then(|c| self.const_to_i64(&c))
            .and_then(|v| usize::try_from(v).ok())
            .map(|bytes| CType::Vector(Box::new(element), bytes))
    }

    pub(super) fn apply_decl_vector_type(&self, da: &mut DeclAnalysis, decl: &Declaration) {
        let Some(element) = da.c_type.clone() else {
            return;
        };
        if element.is_vector() {
            return;
        }
        if let Some(vector_ctype) = self.resolve_decl_vector_ctype(decl, element) {
            da.apply_vector_ctype(vector_ctype);
        }
    }
}

/// Information about a VLA dimension in a function parameter type.
#[derive(Debug)]
pub(super) struct VlaDimInfo {
    /// Whether this dimension is a VLA (runtime variable).
    pub is_vla: bool,
    /// Full dimension expression (if non-constant).
    pub dim_expr: Option<crate::frontend::parser::ast::Expr>,
    /// The name of the variable providing the dimension (e.g., "cols").
    pub dim_expr_name: String,
    /// If not VLA, the constant size value.
    pub const_size: Option<i64>,
    /// The sizeof the element type at this level (for computing strides).
    pub base_elem_size: usize,
}

/// Represents an lvalue - something that can be assigned to.
/// Contains the address (as an IR Value) where the data resides.
#[derive(Debug, Clone, Copy)]
pub(super) enum LValueKind {
    /// A direct variable: the alloca is the address.
    Variable(Value),
    /// An address computed at runtime (e.g., arr[i], *ptr).
    /// The AddressSpace tracks segment overrides (e.g., __seg_gs for per-CPU vars).
    Address(Value, AddressSpace),
    /// A bool lane in a bit-packed ext vector. `byte_addr` identifies its
    /// containing byte and `bit_index` is the lane's dynamic bit position.
    PackedBoolVectorLane {
        byte_addr: Value,
        bit_index: Value,
        address_space: AddressSpace,
    },
    /// A `long double` lane of an ext vector: lanes are 10 bytes apart, so a
    /// store must write the 80-bit image only (`store_x87_lane`); loads are
    /// ordinary (the six bytes read past the lane are inside the object).
    X87VectorLane(Value, AddressSpace),
}

/// An lvalue access: its address plus whether the ACCESS is C-`volatile`.
/// Volatile loads/stores are observable side effects (C11 5.1.2.3): they must
/// be performed exactly as written and are exempt from forwarding, CSE,
/// hoisting, and dead-access elimination.
#[derive(Clone, Copy)]
pub(super) struct LValue {
    pub kind: LValueKind,
    pub volatile: bool,
    /// Reverse scalar_storage_order handling for a member lvalue: the value
    /// must be byte-fixed-up on every load/store (SsoMode::None otherwise).
    pub sso: SsoMode,
    /// The object is `_Atomic`: a load, a store and an update of it are
    /// atomic operations (see `atomic_access`). Set by `lower_lvalue` alone,
    /// from sema's verdict on the expression.
    pub atomic: bool,
}

impl LValue {
    pub(super) fn variable(v: Value, volatile: bool) -> Self {
        LValue {
            kind: LValueKind::Variable(v),
            volatile,
            sso: SsoMode::None,
            atomic: false,
        }
    }
    pub(super) fn address(v: Value, seg: AddressSpace, volatile: bool) -> Self {
        LValue {
            kind: LValueKind::Address(v, seg),
            volatile,
            sso: SsoMode::None,
            atomic: false,
        }
    }
}

/// A single level of switch statement context, pushed/popped as switches nest.
#[derive(Debug)]
pub(super) struct SwitchFrame {
    /// Case values converted to `expr_type`.  Stored at 128 bits so that an
    /// `__int128` switch keeps `case 0xffffffffffffffffull:` (2^64 - 1) apart
    /// from `case -1:` and `case (__int128)1 << 64:` apart from `case 0:`;
    /// for narrower types the value is the sign extension of the old i64.
    pub cases: Vec<(i128, BlockId)>,
    /// GNU case ranges: (low, high, label)
    pub case_ranges: Vec<(i128, i128, BlockId)>,
    /// Disjoint, inclusive intervals in switch-type order, used only for
    /// duplicate diagnostics; dispatch retains the original labels above.
    pub covered: BTreeMap<u128, u128>,
    pub default_label: Option<BlockId>,
    pub expr_type: IrType,
}

impl SwitchFrame {
    /// `v` mapped to a u128 whose unsigned order is the order of the switch
    /// type: unsigned types compare their bit patterns at their width (a
    /// narrow case is the sign extension of its i64 bits), signed types
    /// their values (sign bit flipped).
    fn order_key(&self, v: i128) -> u128 {
        if !self.expr_type.is_unsigned() {
            (v as u128) ^ (1 << 127)
        } else if matches!(self.expr_type, IrType::U128) {
            v as u128
        } else {
            u128::from(v as i64 as u64)
        }
    }

    /// Whether the GNU range `low ... high` names no value of the switch type.
    pub(super) fn is_empty_range(&self, low: i128, high: i128) -> bool {
        self.order_key(low) > self.order_key(high)
    }

    /// Whether a label for the values `low..=high` would repeat a value an
    /// earlier `case` of this switch already names (C11 6.8.4.2p3).  An
    /// empty GNU range (`low > high`) names no value.
    pub(super) fn overlaps(&self, low: i128, high: i128) -> bool {
        let (low, high) = (self.order_key(low), self.order_key(high));
        if low > high {
            return false;
        }
        self.covered
            .range(..=high)
            .next_back()
            .is_some_and(|(_, &end)| end >= low)
    }

    /// Insert the union of a case or range into the interval index. Invalid
    /// empty ranges name nothing. Overlapping erroneous labels are merged too,
    /// so subsequent diagnostics see the same set as the original scan.
    fn cover(&mut self, low: i128, high: i128) {
        let (mut low, mut high) = (self.order_key(low), self.order_key(high));
        if low > high {
            return;
        }
        if let Some((&start, &end)) = self.covered.range(..=low).next_back() {
            if end >= low {
                low = start;
                high = high.max(end);
                self.covered.remove(&start);
            }
        }
        while let Some((&start, &end)) = self.covered.range(low..=high).next() {
            high = high.max(end);
            self.covered.remove(&start);
        }
        self.covered.insert(low, high);
    }

    pub(super) fn add_case(&mut self, value: i128, label: BlockId) {
        self.cover(value, value);
        self.cases.push((value, label));
    }

    pub(super) fn add_range(&mut self, low: i128, high: i128, label: BlockId) {
        self.cover(low, high);
        self.case_ranges.push((low, high, label));
    }
}

/// Consolidated function signature metadata.
/// Replaces 10 parallel HashMaps with a single struct per function.
#[derive(Debug, Clone)]
pub(super) struct FuncSig {
    /// IR return type for inserting narrowing casts after calls.
    pub return_type: IrType,
    /// CType of the return value (for pointer-returning and struct-returning functions).
    pub return_ctype: Option<CType>,
    /// IR types of each parameter, for inserting implicit argument casts.
    pub param_types: Vec<IrType>,
    /// CTypes of each parameter, for complex type argument conversions.
    pub param_ctypes: Vec<CType>,
    /// Flags indicating which parameters are _Bool (need normalization to 0/1).
    pub param_bool_flags: Vec<bool>,
    /// Whether this function is variadic.
    pub is_variadic: bool,
    /// If the function returns a struct > 16 bytes, the struct size (uses hidden sret pointer).
    pub sret_size: Option<usize>,
    /// If the function returns a struct of 9-16 bytes via two registers, the struct size.
    pub two_reg_ret_size: Option<usize>,
    /// Return carrier classes. SysV AMD64 uses one entry per eightbyte for
    /// aggregate returns. On i686, three INTEGER entries mark the Clang
    /// integer ExtVector EAX:EDX:ECX return bundle. Empty when neither applies.
    pub ret_eightbyte_classes: Vec<crate::common::types::EightbyteClass>,
    /// True if the return value is _Float128 (ONE 16-byte XMM return).
    pub ret_is_f128_sse: bool,
    /// The callee returns a 16-byte vector in ONE `%xmm0`
    /// (`Instruction::CallInfo::ret_is_vector128`).
    pub ret_is_vector128: bool,
    /// The aggregate result comes back in the FP registers of this class
    /// through the hidden buffer (`sret_size` is set); see
    /// `AggregateReturn::fp_agg`.
    pub ret_fp_agg_class: Option<crate::common::types::FpAggClass>,
    /// x86-64 X87-class aggregate return (`struct { long double }`): the IR
    /// return value is the `long double` in %st(0); callers store it into a
    /// temporary of the aggregate type and `return` loads it from the object.
    pub ret_x87_aggregate: bool,
    /// x86-64 two-lane `long double` ext vector return: lane 0 in %st(0)
    /// (the IR return value) and lane 1 in %st(1) (`SetReturnF128Second` /
    /// `GetReturnF128Second`), exactly like `_Complex long double`.
    pub ret_x87_pair: bool,
    /// Per-param: true if the param is _Float128 (ONE 16-byte XMM param).
    pub param_is_f128_sse: Vec<bool>,
    /// Per-parameter struct sizes for by-value struct passing ABI.
    /// Each entry is Some(size) if that parameter is a struct/union, None otherwise.
    pub param_struct_sizes: Vec<Option<usize>>,
    /// Per-parameter SysV ABI eightbyte classification for struct params.
    /// Each entry is the classification for that parameter (empty vec for non-struct params).
    pub param_struct_classes: Vec<Vec<crate::common::types::EightbyteClass>>,
    /// Per-parameter FP-register class of by-value aggregates (RISC-V LP64D
    /// flattening or an AAPCS64 HFA/HVA; see `FpAggClass`).
    /// Each entry is Some(..) for struct params that qualify for FP register passing.
    pub param_fp_agg_classes: Vec<Option<crate::common::types::FpAggClass>>,
}

impl FuncSig {
    /// Create a minimal FuncSig for a function pointer variable.
    /// Sets all optional/ABI fields to their defaults (empty/None/false).
    pub fn for_ptr(return_type: IrType, param_types: Vec<IrType>) -> Self {
        FuncSig {
            return_type,
            return_ctype: None,
            param_types,
            param_ctypes: Vec::new(),
            param_bool_flags: Vec::new(),
            is_variadic: false,
            sret_size: None,
            two_reg_ret_size: None,
            ret_eightbyte_classes: Vec::new(),
            ret_is_f128_sse: false,
            ret_is_vector128: false,
            ret_fp_agg_class: None,
            ret_x87_aggregate: false,
            ret_x87_pair: false,
            param_is_f128_sse: Vec::new(),
            param_struct_sizes: Vec::new(),
            param_struct_classes: Vec::new(),
            param_fp_agg_classes: Vec::new(),
        }
    }
}

impl DeclAnalysis {
    /// Determine the IR element type for a global variable's initializer.
    ///
    /// When struct initializers are emitted as byte arrays (Vec<IrConst::I8>),
    /// the global's element type must be I8 instead of the declared type.
    /// This logic is shared between `lower_global_decl` and `lower_local_static_decl`.
    pub fn resolve_global_ty(&self, init: &GlobalInit) -> IrType {
        if matches!(init, GlobalInit::Array(vals) if !vals.is_empty() && matches!(vals[0], IrConst::I8(_)))
            || (self.is_struct && matches!(init, GlobalInit::Array(_)))
        {
            IrType::I8
        } else if matches!(init, GlobalInit::Array(_)) {
            // Check if this is a vector type or array of vectors.
            // Vector globals store element values (e.g., 4x I32 for int vector_size(16)).
            // Use the element type instead of Ptr so each element is emitted at the
            // correct width (e.g., .long for I32 instead of .quad for Ptr on 64-bit).
            if let Some(elem_ir_ty) = self.vector_element_ir_type() {
                return elem_ir_ty;
            }
            // Complex arrays store scalar component pairs (e.g., _Complex float arr[N]
            // stores 2*N F32 values). The fallback type must be the component's IR type
            // (F32/F64/F128) rather than Ptr, so that zero coalescing emits the correct
            // number of bytes per zero element.
            if let Some(complex_ir_ty) = self.complex_component_ir_type() {
                return complex_ir_ty;
            }
            self.var_ty
        } else {
            self.var_ty
        }
    }

    /// Get the IR element type if this is a vector or array-of-vectors type.
    /// Returns None if this is not a vector-related type.
    fn vector_element_ir_type(&self) -> Option<IrType> {
        let ct = self.c_type.as_ref()?;
        // Direct vector type: CType::Vector(elem, size)
        if let Some((elem_ct, _)) = ct.vector_info() {
            return Some(IrType::from_ctype(elem_ct));
        }
        // Array of vectors: CType::Array(Vector(elem, size), count)
        let mut inner = ct;
        while let CType::Array(elem, _) = inner {
            inner = elem.as_ref();
        }
        if let Some((elem_ct, _)) = inner.vector_info() {
            return Some(IrType::from_ctype(elem_ct));
        }
        None
    }

    /// Get the IR component type if this is a complex or array-of-complex type.
    /// Complex arrays are stored as flat scalar pairs (real, imag), so the fallback
    /// type for data emission must be the component type, not Ptr.
    fn complex_component_ir_type(&self) -> Option<IrType> {
        let ct = self.c_type.as_ref()?;
        // Unwrap array layers to find the element type
        let mut inner = ct;
        while let CType::Array(elem, _) = inner {
            inner = elem.as_ref();
        }
        if inner.is_complex() {
            Some(IrType::from_ctype(&inner.complex_component_type()))
        } else {
            None
        }
    }
}

/// Metadata about known functions (signatures, variadic status, ABI handling).
/// Uses a consolidated FuncSig per function instead of parallel HashMaps.
#[derive(Debug, Default)]
pub(super) struct FunctionMeta {
    /// Function name -> consolidated signature.
    pub sigs: FxHashMap<String, FuncSig>,
}

/// Tracks how each original C parameter maps to IR parameters after ABI decomposition.
///
/// Used by `build_ir_params` to record what happened to each original parameter,
/// so `allocate_function_params` knows which registration method to call.
#[derive(Debug)]
pub(super) enum ParamKind {
    /// Normal parameter: 1 IR param at the given index
    Normal(usize),
    /// Struct/union, vector or complex parameter passed by value
    Struct(usize),
    /// Complex float packed into single F64 (x86-64 only)
    ComplexFloatPacked(usize),
    /// i686 Clang ExtVector parameter scalarized into one IR scalar per lane.
    ExtVectorDecomposed(Vec<usize>),
    /// i686 Clang ExtVector parameter passed as 16-byte XMM pieces.
    ExtVectorXmm(Vec<usize>),
}

/// Result of building the IR parameter list for a function.
///
/// Produced by `build_ir_params`, consumed by `allocate_function_params` and
/// `finalize_function`.
pub(super) struct IrParamBuildResult {
    /// The IR parameters to use for the function signature
    pub params: Vec<IrParam>,
    /// Per-original-parameter: how it maps to IR params (indexed by original param index)
    pub param_kinds: Vec<ParamKind>,
    /// Whether the function uses sret (hidden first pointer param)
    pub uses_sret: bool,
}

// --- Construction helpers ---

impl VarInfo {
    /// Construct VarInfo from a DeclAnalysis (shared by both LocalInfo and GlobalInfo).
    pub(super) fn from_analysis(da: &DeclAnalysis) -> Self {
        VarInfo {
            ty: da.var_ty,
            elem_size: da.elem_size,
            is_array: da.is_array,
            pointee_type: da.pointee_type,
            struct_layout: da.struct_layout.clone(),
            is_struct: da.is_struct,
            array_dim_strides: da.array_dim_strides.clone(),
            c_type: da.c_type.clone(),
            is_ptr_to_func_ptr: da.is_ptr_to_func_ptr,
            address_space: AddressSpace::Default,
            explicit_alignment: None,
            type_align: None,
            base_const: da.base_type_const,
        }
    }
}

impl GlobalInfo {
    /// Construct a GlobalInfo from a DeclAnalysis, avoiding repeated field construction.
    pub(super) fn from_analysis(da: &DeclAnalysis) -> Self {
        GlobalInfo {
            var: VarInfo::from_analysis(da),
            asm_register: None,
            base_type_volatile: da.base_type_volatile,
            object_volatile: da.object_volatile,
        }
    }
}

impl LocalInfo {
    /// Construct a LocalInfo for a regular (non-static) local variable from DeclAnalysis.
    pub(super) fn from_analysis(da: &DeclAnalysis, alloca: Value) -> Self {
        LocalInfo {
            var: VarInfo::from_analysis(da),
            alloca,
            alloc_size: da.actual_alloc_size,
            is_bool: da.is_bool,
            static_global_name: None,
            vla_strides: vec![],
            vla_size: None,
            asm_register: None,
            asm_register_has_init: false,
            cleanup_fn: None,
            base_type_volatile: da.base_type_volatile,
            object_volatile: da.object_volatile,
            fptr_sig: None,
        }
    }

    /// Construct a LocalInfo for a static local variable from DeclAnalysis.
    pub(super) fn for_static(da: &DeclAnalysis, static_name: String) -> Self {
        LocalInfo {
            var: VarInfo::from_analysis(da),
            alloca: Value(0), // placeholder; not used for static locals
            alloc_size: da.actual_alloc_size,
            is_bool: da.is_bool,
            static_global_name: Some(static_name),
            vla_strides: vec![],
            vla_size: None,
            asm_register: None,
            asm_register_has_init: false,
            cleanup_fn: None,
            base_type_volatile: da.base_type_volatile,
            object_volatile: da.object_volatile,
            fptr_sig: None,
        }
    }
}

impl DeclAnalysis {
    /// Whether the declared object is itself volatile: for a pointer the
    /// qualifier of the pointer object (`T *volatile p`, `int (*volatile
    /// f)(int)`, `volatile fn_t f`), which the pointee's qualifier in
    /// `base_type_volatile` (`volatile T *p`) says nothing of; for anything
    /// else `base_type_volatile`.  It decides the slot (a volatile object
    /// is never promoted to a register) and the store its initializer is.
    pub(super) fn object_is_volatile(&self) -> bool {
        if self.is_pointer {
            self.object_volatile
        } else {
            self.base_type_volatile
        }
    }
}

/// Whether an access to a variable's own object is volatile. For a pointer
/// variable that is the object qualifier (`int *volatile p`, which the
/// pointee-qualifier `base_type_volatile` of `volatile int *p` does not cover).
/// Pointee accesses use `base_type_volatile` and are decided elsewhere. Other
/// types have their object qualifier in `base_type_volatile`.
pub(super) fn object_access_is_volatile(
    base_type_volatile: bool,
    object_volatile: bool,
    c_type: Option<&CType>,
) -> bool {
    if matches!(c_type, Some(CType::Pointer(..))) {
        object_volatile
    } else {
        base_type_volatile
    }
}

#[cfg(test)]
mod switch_frame_tests {
    use super::SwitchFrame;
    use crate::common::types::IrType;
    use crate::ir::reexports::BlockId;

    fn frame(ty: IrType, cases: &[i128], ranges: &[(i128, i128)]) -> SwitchFrame {
        let mut frame = SwitchFrame {
            cases: Vec::new(),
            case_ranges: Vec::new(),
            covered: Default::default(),
            default_label: None,
            expr_type: ty,
        };
        for &value in cases {
            frame.add_case(value, BlockId(0));
        }
        for &(low, high) in ranges {
            frame.add_range(low, high, BlockId(0));
        }
        frame
    }

    #[test]
    fn indexed_ranges_match_linear_reference_with_overlaps_and_empty_ranges() {
        let mut f = frame(IrType::I32, &[], &[]);
        let mut ranges: Vec<(i128, i128)> = Vec::new();
        let mut seed = 0x1234_5678u32;
        for _ in 0..4000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let low = (seed % 200) as i128 - 100;
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let high = (seed % 200) as i128 - 100;
            let reference =
                low <= high && ranges.iter().any(|&(l, h)| l <= h && l <= high && low <= h);
            assert_eq!(f.overlaps(low, high), reference, "{low}..={high}");
            f.add_range(low, high, BlockId(0));
            ranges.push((low, high));
        }
    }

    #[test]
    fn many_distinct_cases_are_indexed() {
        let mut f = frame(IrType::I32, &[], &[]);
        for value in 0..30_000 {
            assert!(!f.overlaps(value, value));
            f.add_case(value, BlockId(0));
        }
        assert!(f.overlaps(0, 29_999));
        assert!(!f.overlaps(30_000, 30_001));
    }

    #[test]
    fn signed_ranges_order_by_value() {
        let f = frame(IrType::I32, &[-5], &[(10, 20)]);
        assert!(f.overlaps(-5, -5));
        assert!(f.overlaps(-10, -5));
        assert!(!f.overlaps(-4, 9));
        assert!(f.overlaps(20, 30));
        assert!(!f.overlaps(21, 30));
        assert!(f.is_empty_range(3, -3));
        assert!(!f.overlaps(30, -30), "an empty range names nothing");
    }

    #[test]
    fn unsigned_ranges_order_by_bit_pattern() {
        // A U64 case 2^64 - 1 is the i64 -1: it sorts above every positive
        // value, so `1 ... -1` (1 to 2^64 - 1) covers it and `-1 ... 1` is empty.
        let f = frame(IrType::U64, &[-1], &[]);
        assert!(f.overlaps(1, -1));
        assert!(f.is_empty_range(-1, 1));
        assert!(!f.overlaps(-1, 1));
        let g = frame(IrType::U128, &[u128::MAX as i128], &[(0, 10)]);
        assert!(g.overlaps(1 << 100, -1));
        assert!(g.overlaps(5, 5));
        assert!(!g.overlaps(11, 1 << 100));
    }

    #[test]
    fn empty_ranges_already_recorded_overlap_nothing() {
        let f = frame(IrType::I64, &[], &[(9, 1)]);
        assert!(!f.overlaps(5, 5));
        assert!(!f.overlaps(0, 100));
    }

    #[test]
    fn wide_cases_differing_above_bit_63_are_distinct() {
        let f = frame(IrType::I128, &[0, -1, u64::MAX as i128], &[]);
        assert!(!f.overlaps(1 << 64, 1 << 64));
        assert!(f.overlaps(u64::MAX as i128, u64::MAX as i128));
        assert!(!f.overlaps(i128::from(i64::MIN), i128::from(i64::MIN)));
    }
}
