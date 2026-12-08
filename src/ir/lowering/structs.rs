use super::lower::Lowerer;
use crate::common::types::{AddressSpace, CType, IrType, RcLayout, SsoMode, StructLayout};
use crate::frontend::parser::ast::{
    BinOp, Declaration, DerivedDeclarator, Expr, ParamDecl, StructFieldDecl, TypeSpecifier, UnaryOp,
};
use crate::ir::reexports::{Instruction, IrConst, Operand, Value};
use std::rc::Rc;

/// A Clang ext-vector element selection resolved to its root vector.
/// Nested selections compose (`v.wzyx.xy` names lanes 3 and 2 of `v`), so
/// the root is evaluated once and every lane is read or written in place:
/// a nested selection without a repeated lane is an lvalue, as in Clang
/// (sema rejects repeated lanes in a target), and no intermediate vector
/// is materialised.
pub(super) struct ExtVectorSelection<'e> {
    /// The innermost base that is not itself a selection (`v`, `p`, `f()`).
    pub(super) root: &'e Expr,
    /// `root` points to the vector (`p->...`).
    pub(super) root_is_pointer: bool,
    /// The root vector's type.
    pub(super) vector_ct: CType,
    /// The selected lanes of the root, in result order. A lane at or past
    /// the root's logical lane count (a halving selector's padding lane, or
    /// lane 1 of a one-lane vector, which lies outside the object) reads as
    /// zero and absorbs stores without touching memory (`load_vector_lane`,
    /// `store_vector_lane`); Clang reads it as poison.
    pub(super) lanes: Vec<usize>,
    /// The selection's type: the element for one lane, else an ext vector.
    pub(super) result_ct: CType,
}

impl ExtVectorSelection<'_> {
    pub(super) fn elem_ct(&self) -> &CType {
        self.vector_ct.vector_lanes().0
    }

    pub(super) fn logical_lanes(&self) -> usize {
        self.vector_ct.vector_lanes().1
    }
}

/// Dynamic byte/bit cursor for laying out the part of a struct that follows
/// a VLA member (GCC's VLA-in-struct extension).
///
/// The cursor value is `post + runtime` bytes, where `post` is a compile-time
/// byte total and `runtime` is an IR value (the sum of VLA member sizes, plus
/// any post-VLA runtime-aligned deltas folded in by [`Lowerer::vla_cursor_align`]).
/// An open bitfield run tracks `run_bits` of bit-granular placement on top.
///
/// Invariant: at every closed-run boundary, `post + runtime ≡ 0 (mod guarantee)`
/// at runtime. `guarantee` starts at the VLA member's element alignment (its
/// static offset is aligned to it and its runtime size is a multiple of it)
/// and is reduced by `gcd` on fixed deltas or raised by explicit alignment.
/// Every divisor of `guarantee` therefore divides the cursor — which is what
/// makes the SysV bitfield straddle test decidable for
/// `sizeof(T) <= guarantee`.
pub(super) struct VlaDynCursor {
    /// Compile-time byte prefix (VLA member's static offset + fixed deltas).
    pub(super) post: usize,
    /// Runtime byte component, if any VLA member has been seen.
    pub(super) runtime: Option<Value>,
    /// An open bitfield run is placing bits.
    pub(super) run_open: bool,
    /// Bits placed since the run opened (measured from a cursor that was
    /// ≡ 0 (mod guarantee) — every divisor of guarantee divides the run base).
    pub(super) run_bits: u32,
    /// Packed struct: bitfields pack at bit granularity, no unit constraint.
    pub(super) packed: bool,
    /// cursor ≡ 0 (mod guarantee) at every closed-run boundary.
    pub(super) guarantee: usize,
}

impl VlaDynCursor {
    pub(super) fn new(seed_offset: usize, packed: bool) -> Self {
        Self {
            post: seed_offset,
            runtime: None,
            run_open: false,
            run_bits: 0,
            packed,
            guarantee: 1,
        }
    }
}

fn gcd_usize(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd_usize(b, a % b) }
}

impl Lowerer {
    /// Allocation size for a temporary that stores packed small-struct data.
    /// For odd sizes (3/5/6/7), the carrier register type is wider (I32/I64),
    /// so reserve enough bytes to hold the full store without overrunning.
    pub(super) fn packed_spill_alloc_size(size: usize) -> usize {
        let size = if size == 0 { 8 } else { size };
        size.max(Self::packed_store_type(size).size())
    }

    /// Spill packed small-struct data from a scalar/register value into a temporary
    /// alloca and return its address.
    pub(super) fn spill_packed_data_to_alloca(
        &mut self,
        val: Operand,
        size: usize,
        align: usize,
    ) -> Value {
        let alloc_size = Self::packed_spill_alloc_size(size);
        let store_ty = Self::packed_store_type(size);
        let alloca = self.fresh_value();
        self.emit(Instruction::Alloca {
            dest: alloca,
            size: alloc_size,
            ty: store_ty,
            align,
            volatile: false,
            semantic_volatile: false,
        });
        self.emit(Instruction::Store {
            val,
            ptr: alloca,
            ty: store_ty,
            seg_override: AddressSpace::Default,
            volatile: false,
        });
        alloca
    }

    /// Store packed small-struct data to a destination pointer without clobbering
    /// adjacent bytes for odd non-power-of-two sizes (e.g. a 5-byte packed struct
    /// must not overwrite the 3 bytes that follow it when stored as an I64).
    pub(super) fn store_packed_data_exact(&mut self, dest: Value, val: Operand, size: usize) {
        if size == 0 {
            return;
        }
        match size {
            1 | 2 | 4 | 8 => {
                self.emit(Instruction::Store {
                    val,
                    ptr: dest,
                    ty: Self::packed_store_type(size),
                    seg_override: AddressSpace::Default,
                    volatile: false,
                });
            }
            _ => {
                let tmp = self.spill_packed_data_to_alloca(val, size, 0);
                self.emit(Instruction::Memcpy {
                    dest,
                    src: tmp,
                    size,
                });
            }
        }
    }

    /// Load up to 8 bytes of struct data into an I64 carrier value.
    /// Odd sizes are loaded via temp+memcpy to avoid out-of-bounds reads.
    pub(super) fn load_packed_struct_i64(&mut self, src: Value, size: usize) -> Value {
        let size = if size == 0 { 8 } else { size };
        debug_assert!(
            size <= 8,
            "load_packed_struct_i64 expects size <= 8, got {}",
            size
        );

        match size {
            1 => {
                let raw = self.fresh_value();
                self.emit(Instruction::Load {
                    dest: raw,
                    ptr: src,
                    ty: IrType::U8,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                });
                self.emit_cast_val(Operand::Value(raw), IrType::U8, IrType::I64)
            }
            2 => {
                let raw = self.fresh_value();
                self.emit(Instruction::Load {
                    dest: raw,
                    ptr: src,
                    ty: IrType::U16,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                });
                self.emit_cast_val(Operand::Value(raw), IrType::U16, IrType::I64)
            }
            4 => {
                let raw = self.fresh_value();
                self.emit(Instruction::Load {
                    dest: raw,
                    ptr: src,
                    ty: IrType::U32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                });
                self.emit_cast_val(Operand::Value(raw), IrType::U32, IrType::I64)
            }
            8 => {
                let packed = self.fresh_value();
                self.emit(Instruction::Load {
                    dest: packed,
                    ptr: src,
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                });
                packed
            }
            _ => {
                let tmp = self.fresh_value();
                self.emit(Instruction::Alloca {
                    dest: tmp,
                    size: 8,
                    ty: IrType::I64,
                    align: 0,
                    volatile: false,
                    semantic_volatile: false,
                });
                self.emit(Instruction::Store {
                    val: Operand::Const(IrConst::I64(0)),
                    ptr: tmp,
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                });
                self.emit(Instruction::Memcpy {
                    dest: tmp,
                    src,
                    size,
                });
                let packed = self.fresh_value();
                self.emit(Instruction::Load {
                    dest: packed,
                    ptr: tmp,
                    ty: IrType::I64,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                });
                packed
            }
        }
    }

    /// Register a struct/union type definition from a TypeSpecifier, computing and
    /// caching its layout in self.types.struct_layouts. Also recursively registers any
    /// nested struct/union types defined in the fields.
    pub(super) fn register_struct_type(&mut self, ts: &TypeSpecifier) {
        match ts {
            TypeSpecifier::Struct(
                tag,
                Some(fields),
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
                _,
            ) => {
                // Recursively register nested struct/union types in fields
                self.register_nested_struct_types(fields);
                let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                let mut layout = self.compute_struct_union_layout_packed(
                    fields,
                    false,
                    max_field_align,
                    *pragma_pack,
                    reverse_sso.is_some_and(|v| v),
                );
                // Apply struct-level __attribute__((aligned(N))): sets minimum alignment
                layout.apply_struct_aligned(*struct_aligned);
                let key = self.struct_layout_key(tag, false);
                // Record runtime sizeof for structs with VLA members so
                // sizeof(struct s) / sizeof(typedef_of_s) is not a compile-time
                // constant. Bound expressions are evaluated here, at the type
                // definition, matching C99/GCC (later stores to `n` are ignored).
                // (Runs before insert_struct_layout_scoped, which takes the
                // layout by value and the dynamic-offset walk reads it.)
                if self.func_state.is_some() {
                    let captured = self.capture_direct_vla_fields(fields);
                    let size = if let Some((sizes, _)) = &captured {
                        self.compute_vla_struct_sizeof(
                            fields,
                            false,
                            *is_packed,
                            *struct_aligned,
                            *pragma_pack,
                            reverse_sso.is_some_and(|v| v),
                            Some(sizes),
                        )
                    } else {
                        self.compute_vla_size_from_type_spec(ts)
                    };
                    if let Some(vla_size) = size {
                        self.func_mut()
                            .insert_vla_typedef_size_scoped(key.clone(), vla_size);
                        if tag.is_none() {
                            // The declaration machinery will mint its own
                            // `__anon_struct_N` CType key for this definition;
                            // the declaration-level code re-keys this metadata
                            // once that key exists (see lower_local_decl).
                            self.pending_anon_vla
                                .insert(ts as *const TypeSpecifier as usize, key.clone());
                        }
                    }
                    self.compute_vla_field_strides_for_decl(
                        &key,
                        fields,
                        captured.as_ref().map(|(_, bounds)| bounds.as_slice()),
                    );
                    self.compute_vla_field_offsets_for_decl(
                        &key,
                        fields,
                        *is_packed,
                        *pragma_pack,
                        &layout,
                        captured.as_ref().map(|(sizes, _)| sizes.as_slice()),
                    );
                }
                self.insert_struct_layout_scoped(key.clone(), layout);
                // Also invalidate the ctype_cache for this tag so sizeof picks
                // up the new definition
                if tag.is_some() {
                    self.invalidate_ctype_cache_scoped(&key);
                }
            }
            TypeSpecifier::Union(
                tag,
                Some(fields),
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
            ) => {
                // Recursively register nested struct/union types in fields
                self.register_nested_struct_types(fields);
                let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                let mut layout = self.compute_struct_union_layout_packed(
                    fields,
                    true,
                    max_field_align,
                    *pragma_pack,
                    reverse_sso.is_some_and(|v| v),
                );
                // Apply struct-level __attribute__((aligned(N))): sets minimum alignment
                layout.apply_struct_aligned(*struct_aligned);
                let key = self.struct_layout_key(tag, true);
                self.insert_struct_layout_scoped(key.clone(), layout);
                if tag.is_some() {
                    self.invalidate_ctype_cache_scoped(&key);
                }
                if self.func_state.is_some() {
                    let captured = self.capture_direct_vla_fields(fields);
                    let size = if let Some((sizes, _)) = &captured {
                        self.compute_vla_struct_sizeof(
                            fields,
                            true,
                            *is_packed,
                            *struct_aligned,
                            *pragma_pack,
                            reverse_sso.is_some_and(|v| v),
                            Some(sizes),
                        )
                    } else {
                        self.compute_vla_size_from_type_spec(ts)
                    };
                    if let Some(vla_size) = size {
                        self.func_mut()
                            .insert_vla_typedef_size_scoped(key.clone(), vla_size);
                        if tag.is_none() {
                            self.pending_anon_vla
                                .insert(ts as *const TypeSpecifier as usize, key);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Re-key the dynamic VLA metadata recorded for an anonymous record
    /// definition under the CType key the declaration machinery minted for
    /// it. The size, per-field strides and per-field offsets were computed
    /// exactly once at the type definition; member accesses and `sizeof`
    /// look them up through the variable's CType key, which differs from
    /// the registration key for anonymous records.
    pub(super) fn alias_vla_record_metadata(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let Some(fs) = self.func_state.as_ref() else {
            return;
        };
        let size = fs.vla_typedef_sizes.get(from).copied();
        let prefix = format!("{from}::");
        let strides: Vec<(String, Vec<Value>)> = fs
            .vla_field_strides
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(k, v)| (format!("{to}::{}", &k[prefix.len()..]), v.clone()))
            .collect();
        let offsets: Vec<(String, Value)> = fs
            .vla_field_offsets
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(k, v)| (format!("{to}::{}", &k[prefix.len()..]), *v))
            .collect();
        if let Some(size) = size {
            self.func_mut()
                .insert_vla_typedef_size_scoped(to.to_string(), size);
        }
        for (k, v) in strides {
            self.func_mut().insert_vla_field_strides_scoped(k, v);
        }
        for (k, v) in offsets {
            self.func_mut().insert_vla_field_offset_scoped(k, v);
        }
    }

    /// Re-compute struct/union layouts that contain vector typedef fields.
    /// Sema computed these layouts before vector_size was applied to typedefs,
    /// so their field sizes may be wrong (e.g., float4 treated as float instead
    /// of Vector(float, 16)). This updates the EXISTING layout entries by key
    /// rather than creating new ones, since CType::Union/Struct references
    /// use the key assigned by sema.
    pub(super) fn recompute_vector_struct_layouts(
        &mut self,
        tu: &crate::frontend::parser::ast::TranslationUnit,
    ) {
        use crate::frontend::parser::ast::ExternalDecl;
        let mut type_specs_to_recompute: Vec<&TypeSpecifier> = Vec::new();
        for decl in &tu.decls {
            match decl {
                ExternalDecl::Declaration(decl) => {
                    Self::collect_struct_union_type_specs(
                        &decl.type_spec,
                        &mut type_specs_to_recompute,
                    );
                }
                ExternalDecl::FunctionDef(func) => {
                    Self::collect_struct_union_type_specs(
                        &func.return_type,
                        &mut type_specs_to_recompute,
                    );
                    for p in &func.params {
                        Self::collect_struct_union_type_specs(
                            &p.type_spec,
                            &mut type_specs_to_recompute,
                        );
                    }
                }
                ExternalDecl::TopLevelAsm(_) | ExternalDecl::StaticAssert(_) => {}
            }
        }
        for ts in type_specs_to_recompute {
            self.recompute_layout_if_vector_fields(ts);
        }
    }

    /// Collect all struct/union TypeSpecifiers with inline field definitions from a type.
    fn collect_struct_union_type_specs<'a>(
        ts: &'a TypeSpecifier,
        out: &mut Vec<&'a TypeSpecifier>,
    ) {
        match ts {
            TypeSpecifier::Struct(_, Some(fields), ..)
            | TypeSpecifier::Union(_, Some(fields), .., _) => {
                out.push(ts);
                for f in fields {
                    Self::collect_struct_union_type_specs(&f.type_spec, out);
                }
            }
            _ => {}
        }
    }

    /// Re-compute a struct/union layout if any of its fields use vector typedefs.
    /// Updates the existing layout entry in the map using the key from sema.
    fn recompute_layout_if_vector_fields(&mut self, ts: &TypeSpecifier) {
        let (tag, fields, is_union, is_packed, pragma_pack, struct_aligned, reverse_sso) = match ts
        {
            TypeSpecifier::Struct(
                tag,
                Some(fields),
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
                _,
            ) => (
                tag,
                fields,
                false,
                *is_packed,
                *pragma_pack,
                *struct_aligned,
                reverse_sso.is_some_and(|v| v),
            ),
            TypeSpecifier::Union(
                tag,
                Some(fields),
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
            ) => (
                tag,
                fields,
                true,
                *is_packed,
                *pragma_pack,
                *struct_aligned,
                reverse_sso.is_some_and(|v| v),
            ),
            _ => return,
        };
        // Check if any field uses a vector typedef
        let has_vector_field = fields.iter().any(|f| {
            let ctype = self.struct_field_ctype(f);
            ctype.is_vector()
        });
        if !has_vector_field {
            return;
        }

        // Find the existing layout key. For tagged types, use the tag-based key.
        // For anonymous types (e.g., typedef union { ... } name), find the key
        // that sema assigned by searching typedefs for a matching CType.
        let existing_key = if let Some(name) = tag {
            let prefix = if is_union { "union." } else { "struct." };
            Some(format!("{}{}", prefix, name))
        } else {
            let layouts = self.types.borrow_struct_layouts();
            let mut found_key = None;
            for (_, ctype) in self.types.typedefs.iter() {
                match ctype {
                    CType::Struct(key) | CType::Union(key) => {
                        if let Some(layout) = layouts.get(&**key) {
                            if layout.is_union == is_union && layout.fields.len() == fields.len() {
                                found_key = Some(key.to_string());
                                break;
                            }
                        }
                    }
                    _ => {}
                }
            }
            drop(layouts);
            found_key
        };

        if let Some(key) = existing_key {
            let max_field_align = if is_packed { Some(1) } else { pragma_pack };
            let mut layout = self.compute_struct_union_layout_packed(
                fields,
                is_union,
                max_field_align,
                pragma_pack,
                reverse_sso,
            );
            layout.apply_struct_aligned(struct_aligned);
            self.types.insert_struct_layout_from_ref(&key, layout);
        }
    }

    /// The `-g` type to record for a local declared with `ty`.
    ///
    /// Two jobs, both only for a scope that is about to close:
    ///
    /// * **Give each block-scope record definition a key of its own.**  Two
    ///   `struct T`s with different members -- one at file scope, one inside a
    ///   body -- share the source tag `struct.T`, and the DWARF type graph keys
    ///   its DIEs by that string, so one of the two objects was described with
    ///   the other's members (measured: gdb printed `{a = 2}` for a local whose
    ///   type has `a` and `b`).  A definition installed while a lexical scope
    ///   was open was made inside a body -- the type context records those --
    ///   so it is described under `struct.T#d<n>`; `record_name` strips at `#`,
    ///   so the DIE still says `T`, exactly as GCC emits one `T` per
    ///   definition.
    /// * **Keep the layout.**  `pop_scope` undoes a block-scope record when the
    ///   block closes, and DWARF is written after the whole unit is lowered, so
    ///   a key the context no longer holds would be described as an incomplete
    ///   declaration: gdb prints `<incomplete type>` and no member can be read
    ///   (measured on `struct { int a, b; } pair = { n, 2 * n };`).
    ///
    /// The recursion is transitive because a field may itself be a block-scope
    /// record, and it terminates because a key already kept is not visited
    /// again -- a record that mentions itself through a pointer stops there.
    pub(super) fn debug_local_type(&mut self, ty: &CType) -> CType {
        if !self.debug_info {
            return ty.clone();
        }
        self.debug_type_inner(ty)
    }

    fn debug_type_inner(&mut self, ty: &CType) -> CType {
        match ty {
            // A pointer, array or vector type reaches a record through its
            // element or pointee; the object itself has no layout.
            CType::Pointer(inner, quals) => {
                CType::Pointer(Box::new(self.debug_type_inner(inner)), *quals)
            }
            CType::Array(inner, count) => {
                CType::Array(Box::new(self.debug_type_inner(inner)), *count)
            }
            CType::Vector(inner, bytes) => {
                CType::Vector(Box::new(self.debug_type_inner(inner)), *bytes)
            }
            CType::ExtVector(inner, layout) => {
                CType::ExtVector(Box::new(self.debug_type_inner(inner)), *layout)
            }
            CType::Function(function) => {
                let mut rewritten = function.clone();
                rewritten.return_type = self.debug_type_inner(&function.return_type);
                for (ty, _) in &mut rewritten.params {
                    *ty = self.debug_type_inner(ty);
                }
                CType::Function(rewritten)
            }
            CType::Struct(key) | CType::Union(key) => {
                let rewritten = match self.debug_record_key(key) {
                    Some(unique) => unique,
                    None => key.to_string(),
                };
                if !self.debug_record_layouts.contains_key(&rewritten) {
                    let live = self
                        .types
                        .borrow_struct_layouts()
                        .get(key.as_ref())
                        .map(RcLayout::clone);
                    // A forward declaration has no layout to keep, and the
                    // writer's incomplete description is right for it.
                    if let Some(layout) = live {
                        let fields: Vec<CType> =
                            layout.fields.iter().map(|field| field.ty.clone()).collect();
                        // Insert before descending: a record that reaches itself
                        // through a pointer must stop here.
                        self.debug_record_layouts.insert(rewritten.clone(), layout);
                        for field in fields {
                            self.debug_type_inner(&field);
                        }
                    }
                }
                match ty {
                    CType::Union(_) => CType::Union(rewritten.as_str().into()),
                    _ => CType::Struct(rewritten.as_str().into()),
                }
            }
            _ => ty.clone(),
        }
    }

    /// The debug key for the record `key` currently resolves to, when that
    /// definition was installed inside a function body.
    ///
    /// Identity comes from the allocation: installing a definition stores a
    /// fresh `Rc`, so two definitions of one tag hold different addresses even
    /// when their members are equal, and `body_record_layouts` (written when the
    /// definition was installed) says which of them a body owns.  A record whose
    /// definition came from file scope keeps its tag, so a local of that type and
    /// the file-scope objects share one DIE exactly as GCC emits one.
    fn debug_record_key(&mut self, key: &str) -> Option<String> {
        // Outside a body every visible record is a file-scope definition and
        // keeps its tag.
        self.func_state.as_ref()?;
        let identity = self.types.body_record_layout_id(key)?;
        if let Some(existing) = self.debug_record_keys.get(&(key.to_string(), identity)) {
            return Some(existing.clone());
        }
        let unique = format!("{}#d{}", key, self.debug_record_keys.len());
        self.debug_record_keys
            .insert((key.to_string(), identity), unique.clone());
        Some(unique)
    }

    /// Insert a struct layout into the cache, tracking the change in the current
    /// scope frame so it can be undone on scope exit.
    fn insert_struct_layout_scoped(&mut self, key: String, layout: StructLayout) {
        self.types.insert_struct_layout_scoped(key, layout);
    }

    /// Invalidate a ctype_cache entry for a struct/union tag, tracking the change
    /// in the current scope frame so it can be restored on scope exit.
    fn invalidate_ctype_cache_scoped(&mut self, key: &str) {
        self.types.invalidate_ctype_cache_scoped(key);
    }

    /// Recursively register any struct/union types defined inline in field declarations.
    /// This handles cases like:
    ///   struct Outer { struct Inner { int x; } field; };
    /// where `struct Inner` needs to be registered so it can be referenced later.
    fn register_nested_struct_types(&mut self, fields: &[StructFieldDecl]) {
        for field in fields {
            self.register_nested_in_type_spec(&field.type_spec);
        }
    }

    /// Walk a TypeSpecifier and register any struct/union definitions found within it.
    fn register_nested_in_type_spec(&mut self, ts: &TypeSpecifier) {
        match ts {
            TypeSpecifier::Struct(_tag, Some(_fields), .., _) => {
                // This is a struct definition inside a field (named or anonymous) - register it
                self.register_struct_type(ts);
            }
            TypeSpecifier::Union(_tag, Some(_fields), .., _) => {
                // This is a union definition inside a field (named or anonymous) - register it
                self.register_struct_type(ts);
            }
            TypeSpecifier::Pointer(inner, _) => {
                // Walk through pointer types to find nested struct defs
                self.register_nested_in_type_spec(inner);
            }
            TypeSpecifier::Array(inner, _) => {
                self.register_nested_in_type_spec(inner);
            }
            _ => {}
        }
    }

    /// Compute a layout key for a struct/union.
    fn struct_layout_key(&mut self, tag: &Option<String>, is_union: bool) -> String {
        let prefix = if is_union { "union." } else { "struct." };
        if let Some(name) = tag {
            format!("{}{}", prefix, name)
        } else {
            let id = self.next_anon_struct;
            self.next_anon_struct += 1;
            format!("{}__anon_{}", prefix, id)
        }
    }

    /// Get the StructLayout key for a union TypeSpecifier.
    /// Returns the layout map key if the type is a union (directly or via typedef).
    pub(super) fn union_layout_key(&self, ts: &TypeSpecifier) -> Option<String> {
        match ts {
            TypeSpecifier::Union(tag, .., _) => {
                let prefix = "union.";
                tag.as_ref().map(|name| format!("{}{}", prefix, name))
            }
            TypeSpecifier::TypedefName(name) => {
                if let Some(CType::Union(key)) = self.types.typedefs.get(name) {
                    return Some(key.to_string());
                }
                None
            }
            _ => None,
        }
    }

    /// Mark a transparent_union attribute on the union's StructLayout.
    ///
    /// Resolves the union layout key either from the type specifier directly
    /// or by searching through declarator names for typedef aliases.
    /// This is needed in two places: the pre-pass in `lower()` and `lower_global_decl`.
    pub(super) fn mark_transparent_union(&mut self, decl: &Declaration) {
        let mut found_key = self.union_layout_key(&decl.type_spec);
        if found_key.is_none() {
            for declarator in &decl.declarators {
                if !declarator.name.is_empty() {
                    if let Some(CType::Union(key)) = self.types.typedefs.get(&declarator.name) {
                        found_key = Some(key.to_string());
                        break;
                    }
                }
            }
        }
        if let Some(key) = found_key {
            self.mark_transparent_layout(&key);
        }
    }

    /// Mark the union layout under `key` as a transparent union, if GCC keeps
    /// the attribute on it: the first member must have the union's machine
    /// mode. Sema applies the same test before it warns, so the ABI here agrees
    /// with the diagnostic.
    fn mark_transparent_layout(&mut self, key: &str) {
        let admitted = {
            let layouts = self.types.borrow_struct_layouts();
            layouts
                .get(key)
                .is_some_and(|layout| layout.transparent_union_admits_first_member(&*layouts))
        };
        if !admitted {
            return;
        }
        if let Some(layout) = self.types.borrow_struct_layouts_mut().get_mut(key) {
            Rc::make_mut(layout).is_transparent_union = true;
        }
    }

    /// Mark the union layout of every `transparent_union` parameter in the
    /// translation unit's definitions and declarations (prototypes included).
    pub(super) fn mark_transparent_declared_params(
        &mut self,
        tu: &crate::frontend::parser::ast::TranslationUnit,
    ) {
        use crate::frontend::parser::ast::ExternalDecl;
        for decl in &tu.decls {
            match decl {
                ExternalDecl::FunctionDef(func) => self.mark_transparent_params(&func.params),
                ExternalDecl::Declaration(decl) => {
                    for declarator in &decl.declarators {
                        for derived in &declarator.derived {
                            if let DerivedDeclarator::Function(params, ..) = derived {
                                self.mark_transparent_params(params);
                            }
                        }
                    }
                }
                ExternalDecl::TopLevelAsm(_) | ExternalDecl::StaticAssert(_) => {}
            }
        }
    }

    /// Mark the union layout of each `transparent_union` parameter (see
    /// `ParamDecl::is_transparent_union`). The union is named through the
    /// parameter's own CType, so an anonymous union is reached as well.
    pub(super) fn mark_transparent_params(&mut self, params: &[ParamDecl]) {
        for param in params.iter().filter(|p| p.is_transparent_union) {
            let CType::Union(key) = self.type_spec_to_ctype(&param.type_spec) else {
                continue;
            };
            self.mark_transparent_layout(&key);
        }
    }

    /// Get the cached struct layout for a TypeSpecifier, if it's a struct/union type.
    /// Prefers cached layout from struct_layouts when a tag name is available.
    /// Returns Rc<StructLayout> for cheap cloning.
    pub(super) fn get_struct_layout_for_type(&self, ts: &TypeSpecifier) -> Option<RcLayout> {
        // For TypedefName, resolve through CType
        if let TypeSpecifier::TypedefName(name) = ts {
            if let Some(ctype) = self.types.typedefs.get(name) {
                return self.struct_layout_from_ctype(ctype);
            }
            return None;
        }
        // For typeof(expr), resolve through the expression's CType.
        // This handles patterns like typeof(*ptr) where ptr is a struct pointer,
        // which appear in offsetof patterns: &((typeof(*ptr) *)0)->member
        if let TypeSpecifier::Typeof(expr, _) = ts {
            if let Some(ctype) = self.get_expr_ctype(expr) {
                return self.struct_layout_from_ctype(&ctype);
            }
            return None;
        }
        let ts = self.resolve_type_spec(ts);
        match ts {
            TypeSpecifier::Struct(
                tag,
                Some(fields),
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
                _,
            ) => {
                if let Some(tag) = tag {
                    let layouts = self.types.borrow_struct_layouts();
                    if let Some(layout) = layouts
                        .get(&format!("struct.{}", tag))
                        .or_else(|| layouts.get(tag.as_str()))
                    {
                        return Some(layout.clone());
                    }
                } else if let Some(layout) = self.types.get_anon_record_layout((
                    fields.as_ptr() as usize,
                    false,
                    *is_packed,
                    *pragma_pack,
                    *struct_aligned,
                    reverse_sso.is_some_and(|v| v),
                )) {
                    return Some(layout);
                }
                let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                Some(Rc::new(self.compute_struct_union_layout_packed(
                    fields,
                    false,
                    max_field_align,
                    *pragma_pack,
                    reverse_sso.is_some_and(|v| v),
                )))
            }
            TypeSpecifier::Struct(Some(tag), None, .., _) => {
                let layouts = self.types.borrow_struct_layouts();
                layouts
                    .get(&format!("struct.{}", tag))
                    .cloned()
                    .or_else(|| {
                        // Anonymous structs from typeof/ctype_to_type_spec use the
                        // raw CType key (e.g., "__anon_struct_N") as the tag.
                        layouts.get(tag.as_str()).cloned()
                    })
            }
            TypeSpecifier::Union(
                tag,
                Some(fields),
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
            ) => {
                if let Some(tag) = tag {
                    let layouts = self.types.borrow_struct_layouts();
                    if let Some(layout) = layouts
                        .get(&format!("union.{}", tag))
                        .or_else(|| layouts.get(tag.as_str()))
                    {
                        return Some(layout.clone());
                    }
                } else if let Some(layout) = self.types.get_anon_record_layout((
                    fields.as_ptr() as usize,
                    true,
                    *is_packed,
                    *pragma_pack,
                    *struct_aligned,
                    reverse_sso.is_some_and(|v| v),
                )) {
                    return Some(layout);
                }
                let max_field_align = if *is_packed { Some(1) } else { *pragma_pack };
                Some(Rc::new(self.compute_struct_union_layout_packed(
                    fields,
                    true,
                    max_field_align,
                    *pragma_pack,
                    reverse_sso.is_some_and(|v| v),
                )))
            }
            TypeSpecifier::Union(Some(tag), None, .., _) => {
                let layouts = self.types.borrow_struct_layouts();
                layouts.get(&format!("union.{}", tag)).cloned().or_else(|| {
                    // Anonymous unions from typeof/ctype_to_type_spec use the
                    // raw CType key (e.g., "__anon_struct_N") as the tag.
                    layouts.get(tag.as_str()).cloned()
                })
            }
            // For typedef'd array types like `typedef S arr_t[4]`, peel the
            // Array wrapper(s) to find the inner struct/union element type.
            TypeSpecifier::Array(inner, _) => self.get_struct_layout_for_type(inner),
            _ => None,
        }
    }

    /// Get the base address of a struct variable (for member access).
    /// For struct locals, the alloca IS the struct base.
    /// For struct globals, we emit GlobalAddr.
    pub(super) fn get_struct_base_addr(&mut self, expr: &Expr) -> Value {
        // `__builtin_choose_expr(1, s, t).m`: the selected object, not a
        // temporary holding a "call result" (a store through it was lost).
        if let Some(selected) = self.choose_expr_selected(expr) {
            return self.get_struct_base_addr(selected);
        }
        match expr {
            Expr::ConvertVector(_, _, _) | Expr::BitCast(_, _, _) => {
                // Lowering returns the result alloca pointer.
                let op = self.lower_expr(expr);
                return self.operand_to_value(op);
            }
            Expr::Identifier(name, _) => {
                // Static local variables: resolve via mangled global name
                if let Some(mangled) = self.func_mut().static_local_names.get(name).cloned() {
                    let addr = self.fresh_value();
                    self.emit(Instruction::GlobalAddr {
                        dest: addr,
                        name: mangled,
                    });
                    return addr;
                }
                if let Some(info) = self.func_mut().locals.get(name).cloned() {
                    // Static locals: emit fresh GlobalAddr
                    if let Some(ref global_name) = info.static_global_name {
                        let addr = self.fresh_value();
                        self.emit(Instruction::GlobalAddr {
                            dest: addr,
                            name: global_name.clone(),
                        });
                        return addr;
                    }
                    if info.is_struct {
                        // The alloca is the struct base address
                        return info.alloca;
                    }
                    // Vector types also store data inline at their alloca address
                    if info.c_type.as_ref().is_some_and(|ct| ct.is_vector()) {
                        return info.alloca;
                    }
                    // It's a pointer to struct: load the pointer
                    let loaded = self.fresh_value();
                    self.emit(Instruction::Load {
                        volatile: false,
                        dest: loaded,
                        ptr: info.alloca,
                        ty: IrType::Ptr,
                        seg_override: AddressSpace::Default,
                    });
                    return loaded;
                }
                if self.globals.contains_key(name) {
                    // Apply __asm__("label") redirect (glibc hidden_proto data:
                    // `extern struct opaque_auth _null_auth __asm__("__GI__null_auth")
                    // __attribute__((visibility("hidden")))` — member accesses
                    // like `_null_auth.oa_flavor` must reference __GI__null_auth,
                    // otherwise the object has an unversioned plain reference
                    // that no member defines).
                    let resolved_name = self.resolve_ref_name(name);
                    let addr = self.fresh_value();
                    self.emit(Instruction::GlobalAddr {
                        dest: addr,
                        name: resolved_name,
                    });
                    return addr;
                }
                // Unknown - try to evaluate as expression
                let val = self.lower_expr(expr);
                match val {
                    Operand::Value(v) => v,
                    Operand::Const(_) => {
                        let tmp = self.fresh_value();
                        self.emit(Instruction::Copy {
                            dest: tmp,
                            src: val,
                        });
                        tmp
                    }
                }
            }
            Expr::Deref(inner, _) => {
                // (*ptr).field - evaluate ptr to get base address
                let val = self.lower_expr(inner);
                match val {
                    Operand::Value(v) => v,
                    Operand::Const(_) => {
                        let tmp = self.fresh_value();
                        self.emit(Instruction::Copy {
                            dest: tmp,
                            src: val,
                        });
                        tmp
                    }
                }
            }
            Expr::ArraySubscript(base, index, _) => {
                // array[i].field
                self.compute_array_element_addr(base, index)
            }
            Expr::MemberAccess(inner_base, inner_field, _)
            | Expr::PointerMemberAccess(inner_base, inner_field, _)
                if self
                    .vector_member_lanes(
                        inner_base,
                        inner_field,
                        matches!(expr, Expr::PointerMemberAccess(..)),
                    )
                    .is_some_and(|(_, lanes)| lanes.len() > 1) =>
            {
                // `v.zy.x`: the swizzle is a fresh vector temporary; its
                // address is what the outer access indexes.
                let op = self.lower_expr(expr);
                self.operand_to_value(op)
            }
            Expr::MemberAccess(inner_base, inner_field, _) => {
                // Nested member access: s.inner.field
                // A field that follows a VLA member has a runtime offset
                // (recorded by compute_vla_field_offsets_for_decl); it must
                // be preferred over the static layout offset, which treats
                // the VLA member as a zero-size flexible array
                // (gcc.c-torture/execute align-nest.c: s[k].mi resolved at
                // static offset 1 instead of the runtime 4n+5/9).
                let inner_offset = match self.get_vla_field_offset(inner_base, inner_field, false) {
                    Some(vo) => vo,
                    None => {
                        let (off, _) = self.resolve_member_access(inner_base, inner_field);
                        let addr = self.get_struct_base_addr(inner_base);
                        let inner_addr = self.fresh_value();
                        self.emit(Instruction::GetElementPtr {
                            dest: inner_addr,
                            base: addr,
                            offset: Operand::Const(IrConst::ptr_int(off as i64)),
                            ty: IrType::Ptr,
                        });
                        return inner_addr;
                    }
                };
                let inner_base_addr = self.get_struct_base_addr(inner_base);
                let inner_addr = self.fresh_value();
                self.emit(Instruction::GetElementPtr {
                    dest: inner_addr,
                    base: inner_base_addr,
                    offset: Operand::Value(inner_offset),
                    ty: IrType::Ptr,
                });
                inner_addr
            }
            Expr::PointerMemberAccess(inner_base, inner_field, _) => {
                // Nested access via pointer: p->inner.field
                // Load the pointer, compute offset of the inner field, return address
                let ptr_val = self.lower_expr(inner_base);
                let base_addr = match ptr_val {
                    Operand::Value(v) => v,
                    Operand::Const(_) => {
                        let tmp = self.fresh_value();
                        self.emit(Instruction::Copy {
                            dest: tmp,
                            src: ptr_val,
                        });
                        tmp
                    }
                };
                let inner_offset = match self.get_vla_field_offset(inner_base, inner_field, true) {
                    Some(vo) => vo,
                    None => {
                        let (off, _) = self.resolve_pointer_member_access(inner_base, inner_field);
                        let inner_addr = self.fresh_value();
                        self.emit(Instruction::GetElementPtr {
                            dest: inner_addr,
                            base: base_addr,
                            offset: Operand::Const(IrConst::ptr_int(off as i64)),
                            ty: IrType::Ptr,
                        });
                        return inner_addr;
                    }
                };
                let inner_addr = self.fresh_value();
                self.emit(Instruction::GetElementPtr {
                    dest: inner_addr,
                    base: base_addr,
                    offset: Operand::Value(inner_offset),
                    ty: IrType::Ptr,
                });
                inner_addr
            }
            Expr::FunctionCall(func_expr, _, _) => {
                // Function returning a struct: call the function, then store
                // the return value to a temporary alloca so we have an address.
                let struct_size = self.struct_value_size(expr).unwrap_or(8);

                // Every non-packed by-value result (sret, two-register,
                // one-XMM, x87) is already in memory: the call yields its address.
                let returns_address = !self.call_result_is_packed(func_expr, struct_size);

                if returns_address {
                    // lower_expr returns the result buffer's address directly.
                    let val = self.lower_expr(expr);
                    match val {
                        Operand::Value(v) => v,
                        Operand::Const(_) => {
                            let tmp = self.fresh_value();
                            self.emit(Instruction::Copy {
                                dest: tmp,
                                src: val,
                            });
                            tmp
                        }
                    }
                } else {
                    // Small struct (<= 8 bytes): return value in rax IS
                    // the packed struct data, not an address.
                    let val = self.lower_expr(expr);
                    let alloca = self.fresh_value();
                    let alloc_size = if struct_size > 0 { struct_size } else { 8 };
                    let store_ty = Self::packed_store_type(alloc_size);
                    self.emit(Instruction::Alloca {
                        dest: alloca,
                        size: alloc_size,
                        ty: store_ty,
                        align: 0,
                        volatile: false,
                        semantic_volatile: false,
                    });
                    self.emit(Instruction::Store {
                        volatile: false,
                        val,
                        ptr: alloca,
                        ty: store_ty,
                        seg_override: AddressSpace::Default,
                    });
                    alloca
                }
            }
            // Ternary and assignment on struct values produce rvalues (temporaries).
            // We must copy the struct data to a fresh temporary so that subsequent
            // member writes don't modify the original objects.
            Expr::Conditional(cond, then_expr, else_expr, _)
                if self
                    .packed_vector_conditional_shape(cond, then_expr, else_expr)
                    .is_some() =>
            {
                // Packed vector `?:` (`vector_simd.rs`): the result is a
                // fresh merge temporary no other expression can name, so it
                // is the object itself -- no defensive copy.
                let val = self.lower_expr(expr);
                self.operand_to_value(val)
            }
            Expr::Conditional(_, _, _, _)
            | Expr::GnuConditional(_, _, _)
            | Expr::Assign(_, _, _) => {
                if let Some(struct_size) = self.struct_value_size(expr) {
                    if self.expr_produces_packed_struct_data(expr) {
                        // Small struct packed in a register: spill to alloca
                        let val = self.lower_expr(expr);
                        let alloca = self.fresh_value();
                        let alloc_size = if struct_size > 0 { struct_size } else { 8 };
                        let store_ty = Self::packed_store_type(alloc_size);
                        self.emit(Instruction::Alloca {
                            dest: alloca,
                            size: alloc_size,
                            ty: store_ty,
                            align: 0,
                            volatile: false,
                            semantic_volatile: false,
                        });
                        self.emit(Instruction::Store {
                            volatile: false,
                            val,
                            ptr: alloca,
                            ty: store_ty,
                            seg_override: AddressSpace::Default,
                        });
                        alloca
                    } else {
                        // Struct returned by address: copy to a fresh temporary
                        let src_val = self.lower_expr(expr);
                        let src_addr = self.operand_to_value(src_val);
                        let tmp_alloca = self.fresh_value();
                        self.emit(Instruction::Alloca {
                            dest: tmp_alloca,
                            size: struct_size,
                            ty: IrType::Ptr,
                            align: 0,
                            volatile: false,
                            semantic_volatile: false,
                        });
                        self.emit(Instruction::Memcpy {
                            dest: tmp_alloca,
                            src: src_addr,
                            size: struct_size,
                        });
                        tmp_alloca
                    }
                } else {
                    // Not a struct type - evaluate normally
                    let val = self.lower_expr(expr);
                    match val {
                        Operand::Value(v) => v,
                        Operand::Const(_) => {
                            let tmp = self.fresh_value();
                            self.emit(Instruction::Copy {
                                dest: tmp,
                                src: val,
                            });
                            tmp
                        }
                    }
                }
            }
            _ => {
                // For expressions that might produce packed struct data (e.g. ternary
                // with struct-returning function calls), detect and spill to an alloca.
                if self.expr_produces_packed_struct_data(expr) {
                    let struct_size = self.struct_value_size(expr).unwrap_or(8);
                    let val = self.lower_expr(expr);
                    let alloca = self.fresh_value();
                    let alloc_size = if struct_size > 0 { struct_size } else { 8 };
                    let store_ty = Self::packed_store_type(alloc_size);
                    self.emit(Instruction::Alloca {
                        dest: alloca,
                        size: alloc_size,
                        ty: store_ty,
                        align: 0,
                        volatile: false,
                        semantic_volatile: false,
                    });
                    self.emit(Instruction::Store {
                        volatile: false,
                        val,
                        ptr: alloca,
                        ty: store_ty,
                        seg_override: AddressSpace::Default,
                    });
                    alloca
                } else {
                    let val = self.lower_expr(expr);
                    match val {
                        Operand::Value(v) => v,
                        Operand::Const(_) => {
                            let tmp = self.fresh_value();
                            self.emit(Instruction::Copy {
                                dest: tmp,
                                src: val,
                            });
                            tmp
                        }
                    }
                }
            }
        }
    }

    /// Check if an expression produces packed struct data (non-address value)
    /// rather than a pointer to struct data. This happens for small structs
    /// (<= 8 bytes) returned from non-sret, non-two-reg function calls, either
    /// directly or through ternary/comma expressions.
    pub(super) fn expr_produces_packed_struct_data(&self, expr: &Expr) -> bool {
        match expr {
            Expr::FunctionCall(func_expr, _, _) => {
                let size = self.struct_value_size(expr).unwrap_or(8);
                self.call_result_is_packed(func_expr, size)
            }
            // A vector-typed wrapper never yields its operand's packed carrier:
            // `lower_expr` spills it (`spill_packed_vector_wrapper`), so it
            // yields the vector's address, as every other vector rvalue does.
            Expr::Conditional(..)
            | Expr::GnuConditional(..)
            | Expr::Comma(..)
            | Expr::StmtExpr(..)
                if self.get_expr_ctype(expr).is_some_and(|ct| ct.is_vector()) =>
            {
                false
            }
            _ => self.wrapper_forwards_packed_data(expr),
        }
    }

    /// Whether a conditional, comma or statement expression, lowered as is,
    /// yields the packed register carrier of one of its operands (a small
    /// aggregate returned in registers) rather than an address.
    pub(super) fn wrapper_forwards_packed_data(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Conditional(_, then_expr, else_expr, _) => {
                // If either branch produces packed struct data, the ternary does too
                self.expr_produces_packed_struct_data(then_expr)
                    || self.expr_produces_packed_struct_data(else_expr)
            }
            Expr::GnuConditional(cond, else_expr, _) => {
                self.expr_produces_packed_struct_data(cond)
                    || self.expr_produces_packed_struct_data(else_expr)
            }
            Expr::Comma(_, last, _) => self.expr_produces_packed_struct_data(last),
            Expr::StmtExpr(compound, _) => {
                // Statement expression: check if the last expression statement
                // produces packed struct data (e.g., ({ pfn_pte(...); }))
                return compound
                    .value_expr()
                    .is_some_and(|v| self.expr_produces_packed_struct_data(v));
            }
            _ => false,
        }
    }

    /// Look up the struct layout for a member access expression.
    /// For direct access (s.field), gets the layout of the base expression.
    /// For pointer access (p->field), gets the layout that the pointer points to.
    fn get_member_layout(&self, base_expr: &Expr, is_pointer_access: bool) -> Option<RcLayout> {
        if is_pointer_access {
            self.get_pointed_struct_layout(base_expr)
        } else {
            self.get_layout_for_expr(base_expr)
        }
    }

    /// Whether the access `base.field` (or `base->field`) is a volatile access
    /// because the member was declared volatile (`volatile u32 ctrl;`,
    /// `int *volatile p;`, or a typedef'd volatile array element).
    pub(super) fn member_is_volatile(
        &self,
        base_expr: &Expr,
        is_pointer_access: bool,
        field_name: &str,
    ) -> bool {
        let Some(layout) = self.get_member_layout(base_expr, is_pointer_access) else {
            return false;
        };
        let layouts = self.types.borrow_struct_layouts();
        match layout.field_volatility(field_name, &*layouts) {
            Some((base, object, ty)) => {
                super::definitions::object_access_is_volatile(base, object, Some(&ty))
            }
            None => false,
        }
    }

    /// Resolve member access: returns (byte_offset, ir_type_of_field).
    /// Works for both direct (s.field) and pointer (p->field) access.
    pub(super) fn resolve_member_access(
        &self,
        base_expr: &Expr,
        field_name: &str,
    ) -> (usize, IrType) {
        self.resolve_member_access_impl(base_expr, field_name, false)
    }

    /// Look up the reverse-SSO handling mode of a member access.
    /// Returns SsoMode::None when the record is native-order or the member is
    /// not found (the overwhelmingly common case, at zero layout cost).
    pub(super) fn sso_mode_of_member(
        &self,
        base_expr: &Expr,
        is_pointer_access: bool,
        field_name: &str,
    ) -> SsoMode {
        self.sso_storage_of_member(base_expr, is_pointer_access, field_name)
            .0
    }

    /// Look up the reverse-SSO mode AND the unit-wide access storage type
    /// (for standard bitfields sharing a multi-byte unit under reverse SSO).
    pub(super) fn sso_storage_of_member(
        &self,
        base_expr: &Expr,
        is_pointer_access: bool,
        field_name: &str,
    ) -> (SsoMode, Option<CType>) {
        if let Some(layout) = self.get_member_layout(base_expr, is_pointer_access) {
            if !layout.reverse_sso {
                return (SsoMode::None, None);
            }
            for f in &layout.fields {
                if f.name == field_name {
                    return (f.sso, f.sso_storage_ty.clone());
                }
            }
        }
        (SsoMode::None, None)
    }

    /// Resolve pointer member access (p->field): returns (byte_offset, ir_type_of_field).
    pub(super) fn resolve_pointer_member_access(
        &self,
        base_expr: &Expr,
        field_name: &str,
    ) -> (usize, IrType) {
        self.resolve_member_access_impl(base_expr, field_name, true)
    }

    fn resolve_member_access_impl(
        &self,
        base_expr: &Expr,
        field_name: &str,
        is_pointer: bool,
    ) -> (usize, IrType) {
        if let Some(layout) = self.get_member_layout(base_expr, is_pointer) {
            if let Some((offset, ctype)) =
                layout.field_offset(field_name, &*self.types.borrow_struct_layouts())
            {
                return (offset, IrType::from_ctype(&ctype));
            }
        }
        (0, IrType::I32)
    }

    /// Resolve member access with full bitfield info.
    /// Returns (byte_offset, ir_type, Option<(bit_offset, bit_width)>).
    pub(super) fn resolve_member_access_full(
        &self,
        base_expr: &Expr,
        field_name: &str,
    ) -> (usize, IrType, Option<(u32, u32)>) {
        self.resolve_member_access_full_impl(base_expr, field_name, false)
    }

    /// Resolve pointer member access with full bitfield info.
    pub(super) fn resolve_pointer_member_access_full(
        &self,
        base_expr: &Expr,
        field_name: &str,
    ) -> (usize, IrType, Option<(u32, u32)>) {
        self.resolve_member_access_full_impl(base_expr, field_name, true)
    }

    fn resolve_member_access_full_impl(
        &self,
        base_expr: &Expr,
        field_name: &str,
        is_pointer: bool,
    ) -> (usize, IrType, Option<(u32, u32)>) {
        if self
            .vector_member_lanes(base_expr, field_name, is_pointer)
            .is_some()
        {
            let (offset, ir_ty, bf, _) =
                self.resolve_member_access_with_ctype_impl(base_expr, field_name, is_pointer);
            return (offset, ir_ty, bf);
        }
        if let Some(layout) = self.get_member_layout(base_expr, is_pointer) {
            if let Some(fl) = layout.field_layout(field_name) {
                let ir_ty = IrType::from_ctype(&fl.ty);
                let bf = match (fl.bit_offset, fl.bit_width) {
                    (Some(bo), Some(bw)) => Some((bo, bw)),
                    _ => None,
                };
                return (fl.offset, ir_ty, bf);
            }
            // Fallback: search anonymous struct/union members recursively,
            // preserving bitfield metadata (bit_offset, bit_width).
            if let Some((offset, ctype, bit_offset, bit_width)) =
                layout.field_offset_with_bitfield(field_name, &*self.types.borrow_struct_layouts())
            {
                let bf = match (bit_offset, bit_width) {
                    (Some(bo), Some(bw)) => Some((bo, bw)),
                    _ => None,
                };
                return (offset, IrType::from_ctype(&ctype), bf);
            }
        }
        (0, IrType::I32, None)
    }

    /// Try to determine the struct layout that an expression (a pointer) points to.
    fn get_pointed_struct_layout(&self, expr: &Expr) -> Option<RcLayout> {
        match expr {
            Expr::Identifier(name, _) => {
                // Check static locals first (only in function context)
                if let Some(ref fs) = self.func_state {
                    if let Some(mangled) = fs.static_local_names.get(name) {
                        if let Some(ginfo) = self.globals.get(mangled) {
                            if ginfo.struct_layout.is_some() {
                                return ginfo.struct_layout.clone();
                            }
                        }
                    }
                }
                // Check if this variable has struct layout info (pointer to struct).
                // Prefer live lookup from struct_layouts over the VarInfo snapshot,
                // because the snapshot may be stale when a struct tag is redefined
                // in the current scope (the VarInfo was captured at declaration time
                // before the full struct definition was processed).
                if let Some(vi) = self.lookup_var_info(name) {
                    // First try live lookup via c_type -> struct_layouts map
                    if let Some(ref ct) = vi.c_type {
                        if let Some(layout) = self.resolve_struct_from_pointer_ctype(ct) {
                            return Some(layout);
                        }
                    }
                    // Fall back to the snapshot captured at declaration time
                    if let Some(ref layout) = vi.struct_layout {
                        return Some(layout.clone());
                    }
                }
                // Fallback: resolve struct layout from the variable's CType
                // (handles forward-declared struct pointers where layout was None at decl time,
                // and array typedef parameters like `typedef struct S arr[1]`)
                match self.get_expr_ctype(expr).as_ref() {
                    Some(CType::Pointer(pointee, _)) | Some(CType::Array(pointee, _)) => {
                        return self.struct_layout_from_ctype(pointee);
                    }
                    _ => {}
                }
                None
            }
            Expr::MemberAccess(base, field, _) | Expr::PointerMemberAccess(base, field, _) => {
                let is_ptr = matches!(expr, Expr::PointerMemberAccess(..));
                self.resolve_field_struct_layout(base, field, is_ptr, true)
            }
            Expr::UnaryOp(UnaryOp::PreInc | UnaryOp::PreDec, inner, _) => {
                self.get_pointed_struct_layout(inner)
            }
            Expr::PostfixOp(_, inner, _) => self.get_pointed_struct_layout(inner),
            Expr::BinaryOp(op, lhs, rhs, _) if matches!(op, BinOp::Add | BinOp::Sub) => {
                // Pointer arithmetic: (p + i) or (p - i) preserves the pointed-to struct type
                if let Some(layout) = self.get_pointed_struct_layout(lhs) {
                    return Some(layout);
                }
                // Try rhs for commutative case: (i + p)
                if matches!(op, BinOp::Add) {
                    if let Some(layout) = self.get_pointed_struct_layout(rhs) {
                        return Some(layout);
                    }
                }
                None
            }
            Expr::Cast(type_spec, inner, _, _) => {
                // Cast to struct pointer type
                if let Some(layout) = self.get_struct_layout_for_pointer_type(type_spec) {
                    return Some(layout);
                }
                // Try inner expression
                self.get_pointed_struct_layout(inner)
            }
            Expr::ArraySubscript(base, _index, _) => {
                // A pointer-to-array subscript yields an array lvalue.  When
                // that lvalue is immediately used with `->`, its element
                // struct layout must be recovered without loading the first
                // word of the array as though it were a pointer.
                if let Some(ctype) = self.get_expr_ctype(expr) {
                    match ctype {
                        CType::Array(element, _) => {
                            if let Some(layout) = self.struct_layout_from_ctype(&element) {
                                return Some(layout);
                            }
                        }
                        CType::Struct(_) | CType::Union(_) => {
                            if let Some(layout) = self.struct_layout_from_ctype(&ctype) {
                                return Some(layout);
                            }
                        }
                        _ => {}
                    }
                }
                // Preserve the array-of-pointers case (pp[i]->field), then
                // use the value-layout resolver for other array expressions.
                if let Some(CType::Array(element, _) | CType::Pointer(element, _)) =
                    self.get_expr_ctype(base).as_ref()
                {
                    if let CType::Pointer(pointee, _) = element.as_ref() {
                        if let Some(layout) = self.struct_layout_from_ctype(pointee) {
                            return Some(layout);
                        }
                    }
                }
                self.get_layout_for_expr(expr)
                    .or_else(|| self.get_pointed_struct_layout(base))
            }
            Expr::AddressOf(inner, _) => {
                // &expr - result is a pointer to expr's type
                self.get_layout_for_expr(inner)
            }
            Expr::Deref(inner, _) => {
                // *pp where pp is a pointer to pointer to struct
                // or *pa where pa is a pointer to array of struct (array decays to struct pointer)
                if let Some(CType::Pointer(inner_ct, _)) = self.get_expr_ctype(inner).as_ref() {
                    if let CType::Pointer(pointee, _) = inner_ct.as_ref() {
                        return self.struct_layout_from_ctype(pointee);
                    }
                    // Pointer to array of struct: *pa dereferences to the array,
                    // which decays to a pointer to the element struct type.
                    // This handles patterns like cpumask_var_t (typedef struct cpumask[1])
                    // where &var is pointer-to-array and *&var decays to struct pointer.
                    if let CType::Array(elem, _) = inner_ct.as_ref() {
                        return self.struct_layout_from_ctype(elem);
                    }
                }
                // Fallback: propagate through inner
                self.get_pointed_struct_layout(inner)
            }
            Expr::FunctionCall(func, _, _) => {
                self.resolve_func_call_struct_layout(func, expr, true)
            }
            Expr::Conditional(_, then_expr, else_expr, _) => {
                // Try both branches: one may be a typed struct pointer and
                // the other may be (void*)0 (e.g., ql_last macro pattern).
                self.get_pointed_struct_layout(then_expr)
                    .or_else(|| self.get_pointed_struct_layout(else_expr))
            }
            Expr::GnuConditional(cond, else_expr, _) => self
                .get_pointed_struct_layout(cond)
                .or_else(|| self.get_pointed_struct_layout(else_expr)),
            Expr::Comma(_, last, _) => self.get_pointed_struct_layout(last),
            Expr::StmtExpr(..) => {
                // Statement expression: use CType resolution to find the
                // pointed-to struct type, since inner variables may not be
                // in scope yet during layout lookup.
                if let Some(CType::Pointer(pointee, _)) = self.get_expr_ctype(expr).as_ref() {
                    return self.struct_layout_from_ctype(pointee);
                }
                None
            }
            Expr::Assign(lhs, rhs, _) | Expr::CompoundAssign(_, lhs, rhs, _) => {
                // For assignment, the result has the LHS type; try LHS first, then RHS
                if let Some(layout) = self.get_pointed_struct_layout(lhs) {
                    return Some(layout);
                }
                self.get_pointed_struct_layout(rhs)
            }
            _ => {
                // Generic fallback: try CType-based resolution
                if let Some(ctype) = self.get_expr_ctype(expr) {
                    if let CType::Pointer(pointee, _) = &ctype {
                        return self.struct_layout_from_ctype(pointee);
                    }
                    // Array of struct decays to struct pointer (e.g., after deref of
                    // pointer-to-array-of-struct, as in typedef struct S arr_t[1] patterns).
                    if let CType::Array(elem, _) = &ctype {
                        return self.struct_layout_from_ctype(elem);
                    }
                }
                None
            }
        }
    }

    /// Get struct layout from a CType (struct or union).
    /// Prefers cached layout from struct_layouts when available.
    pub(super) fn struct_layout_from_ctype(&self, ctype: &CType) -> Option<RcLayout> {
        match ctype {
            CType::Struct(key) | CType::Union(key) => self
                .types
                .borrow_struct_layouts()
                .get(key.as_ref())
                .cloned(),
            _ => None,
        }
    }

    /// Get struct layout from a type specifier that should be a pointer to struct
    fn get_struct_layout_for_pointer_type(&self, type_spec: &TypeSpecifier) -> Option<RcLayout> {
        let ctype = self.type_spec_to_ctype(type_spec);
        if let CType::Pointer(pointee, _) = &ctype {
            return self.struct_layout_from_ctype(pointee);
        }
        None
    }

    /// Try to get the struct layout for an expression (value, not pointer).
    fn get_layout_for_expr(&self, expr: &Expr) -> Option<RcLayout> {
        match expr {
            Expr::Identifier(name, _) => {
                // Check static locals first (resolved via mangled name)
                // Use func_state directly to avoid panic when called from global initializer context
                if let Some(ref fs) = self.func_state {
                    if let Some(mangled) = fs.static_local_names.get(name) {
                        if let Some(ginfo) = self.globals.get(mangled) {
                            return ginfo.struct_layout.clone();
                        }
                    }
                }
                if let Some(vi) = self.lookup_var_info(name) {
                    return vi.struct_layout.clone();
                }
                None
            }
            Expr::MemberAccess(base, field, _) | Expr::PointerMemberAccess(base, field, _) => {
                let is_ptr = matches!(expr, Expr::PointerMemberAccess(..));
                self.resolve_field_struct_layout(base, field, is_ptr, false)
            }
            Expr::ArraySubscript(base, _, _) => {
                // array[i] where array is of struct type
                // First try getting the layout directly from base
                if let Some(layout) = self.get_layout_for_expr(base) {
                    return Some(layout);
                }
                // If base is a member access yielding an array of structs,
                // use CType to resolve the element type
                if let Some(base_ctype) = self.get_expr_ctype(base) {
                    let inner = match &base_ctype {
                        CType::Array(elem, _) => Some(elem.as_ref()),
                        CType::Pointer(pointee, _) => Some(pointee.as_ref()),
                        _ => None,
                    };
                    if let Some(inner_ct) = inner {
                        if let Some(layout) = self.struct_layout_from_ctype(inner_ct) {
                            return Some(layout);
                        }
                    }
                }
                // Also try: base is a pointer to struct/union (for ptr[i] patterns)
                self.get_pointed_struct_layout(base)
            }
            Expr::CompoundLiteral(type_spec, _, _, _) | Expr::BitCast(type_spec, _, _) => {
                // Compound literal / bit_cast: get layout from the type specifier
                self.get_struct_layout_for_type(type_spec)
            }
            Expr::Deref(inner, _) => {
                // (*ptr) where ptr points to a struct
                self.get_pointed_struct_layout(inner)
            }
            Expr::Cast(type_spec, inner, _, _) => {
                // Cast to struct type, or cast wrapping a compound literal
                self.get_struct_layout_for_type(type_spec)
                    .or_else(|| self.get_layout_for_expr(inner))
            }
            Expr::FunctionCall(func, _, _) => {
                self.resolve_func_call_struct_layout(func, expr, false)
            }
            Expr::Assign(lhs, _, _) | Expr::CompoundAssign(_, lhs, _, _) => {
                self.get_layout_for_expr(lhs)
            }
            Expr::Conditional(_, then_expr, _, _) => self.get_layout_for_expr(then_expr),
            Expr::GnuConditional(cond, _, _) => self.get_layout_for_expr(cond),
            Expr::Comma(_, last, _) => self.get_layout_for_expr(last),
            Expr::StmtExpr(..) => {
                // Statement expression: use CType resolution (which handles
                // inner scopes via sema) to find the struct type, since the
                // inner variables may not be in scope yet during layout lookup.
                if let Some(ctype) = self.get_expr_ctype(expr) {
                    return self.struct_layout_from_ctype(&ctype);
                }
                None
            }
            Expr::VaArg(_, type_spec, _) => self.get_struct_layout_for_type(type_spec),
            _ => None,
        }
    }

    /// Shared helper: given a field access (base.field or base->field), resolve the
    /// struct layout of the field's type. Used by both get_pointed_struct_layout and
    /// get_layout_for_expr for their MemberAccess/PointerMemberAccess arms.
    ///
    /// `is_pointer_base`: whether the base is accessed via pointer (->)
    /// `want_pointer_deref`: whether the caller wants the field treated as a pointer
    ///   (true for get_pointed_struct_layout: field is a pointer to struct, resolve its pointee)
    ///   (false for get_layout_for_expr: field is a struct, resolve its own layout)
    fn resolve_field_struct_layout(
        &self,
        base: &Expr,
        field: &str,
        is_pointer_base: bool,
        want_pointer_deref: bool,
    ) -> Option<RcLayout> {
        let base_layout = self.get_member_layout(base, is_pointer_base)?;
        let (_offset, ctype) =
            base_layout.field_offset(field, &*self.types.borrow_struct_layouts())?;
        if want_pointer_deref {
            // Caller wants what the field points to (get_pointed_struct_layout path)
            if let Some(layout) = self.resolve_struct_from_pointer_ctype(&ctype) {
                return Some(layout);
            }
        } else {
            // Caller wants the field's own layout (get_layout_for_expr path)
            if let Some(layout) = self.struct_layout_from_ctype(&ctype) {
                return Some(layout);
            }
        }
        // Both paths: if the field is an array of structs, resolve the element type
        if let CType::Array(ref elem, _) = ctype {
            return self.struct_layout_from_ctype(elem);
        }
        None
    }

    /// Shared helper: resolve struct layout from a function call expression.
    /// For get_pointed_struct_layout: the return type is a pointer to struct, resolve its pointee.
    /// For get_layout_for_expr: the return type is a struct, resolve its layout.
    fn resolve_func_call_struct_layout(
        &self,
        func: &Expr,
        call_expr: &Expr,
        want_pointer_deref: bool,
    ) -> Option<RcLayout> {
        // Try direct function name first
        if let Expr::Identifier(name, _) = func {
            if let Some(ctype) = self
                .func_meta
                .sigs
                .get(name.as_str())
                .and_then(|s| s.return_ctype.as_ref())
            {
                if want_pointer_deref {
                    if let CType::Pointer(pointee, _) = ctype {
                        return self.struct_layout_from_ctype(pointee);
                    }
                } else if let Some(layout) = self.struct_layout_from_ctype(ctype) {
                    return Some(layout);
                }
            }
        }
        // For indirect calls through function pointers, resolve from CType
        if let Some(ctype) = self.get_expr_ctype(call_expr) {
            if want_pointer_deref {
                if let CType::Pointer(pointee, _) = &ctype {
                    return self.struct_layout_from_ctype(pointee);
                }
            } else {
                return self.struct_layout_from_ctype(&ctype);
            }
        }
        None
    }

    /// `base.field` / `base->field` where the (pointed-to) base is a Clang
    /// ext vector: the vector type and the lanes the component spelling
    /// names (`v.x` -> [0], `v.zy` -> [2, 1]). `None` for anything else, so
    /// every member-access resolver below falls through to struct lookup.
    /// Without this, `v.x` on an ext vector silently resolved to "no such
    /// field": offset 0, type int -- a miscompile with no diagnostic.
    pub(super) fn vector_member_lanes(
        &self,
        base_expr: &Expr,
        field_name: &str,
        is_pointer: bool,
    ) -> Option<(CType, Vec<usize>)> {
        let base_ct = self.get_expr_ctype(base_expr)?;
        let vec_ct = if is_pointer {
            match base_ct {
                CType::Pointer(inner, _) | CType::Array(inner, _) => *inner,
                _ => return None,
            }
        } else {
            base_ct
        };
        let lanes = vec_ct.ext_vector_swizzle(field_name)?;
        Some((vec_ct, lanes))
    }

    /// The ext-vector element selection `expr` (`v.zx`, `p->hi`,
    /// `v.wzyx.xy`) resolved to its root vector; `None` for anything else.
    pub(super) fn ext_vector_selection_expr<'e>(
        &self,
        expr: &'e Expr,
    ) -> Option<ExtVectorSelection<'e>> {
        match expr {
            Expr::MemberAccess(b, f, _) => self.ext_vector_selection_parts(b, f, false),
            Expr::PointerMemberAccess(b, f, _) => self.ext_vector_selection_parts(b, f, true),
            _ => None,
        }
    }

    /// `base.field` / `base->field` as an ext-vector element selection
    /// resolved to its root vector (see [`ExtVectorSelection`]).
    pub(super) fn ext_vector_selection_parts<'e>(
        &self,
        base_expr: &'e Expr,
        field_name: &str,
        is_pointer: bool,
    ) -> Option<ExtVectorSelection<'e>> {
        let (vector_ct, lanes) = self.vector_member_lanes(base_expr, field_name, is_pointer)?;
        let (elem, _) = vector_ct.vector_info()?;
        let result_ct = CType::ext_vector_selection_ctype(elem, lanes.len())?;
        if !is_pointer {
            if let Some(mut inner) = self.ext_vector_selection_expr(base_expr) {
                // Lane `l` of the inner selection is lane `inner.lanes[l]`
                // of the root. A halving selector may name the inner
                // selection's own padding lane, which is no lane of the
                // root: it maps past the root's logical lanes, where it
                // reads as zero and absorbs stores like any padding lane.
                let past = inner.logical_lanes();
                inner.lanes = lanes
                    .iter()
                    .map(|&l| inner.lanes.get(l).copied().unwrap_or(past))
                    .collect();
                inner.result_ct = result_ct;
                return Some(inner);
            }
        }
        Some(ExtVectorSelection {
            root: base_expr,
            root_is_pointer: is_pointer,
            vector_ct,
            lanes,
            result_ct,
        })
    }

    /// The address space and volatility of the root vector of `sel`.
    pub(super) fn ext_vector_selection_access(
        &self,
        sel: &ExtVectorSelection<'_>,
    ) -> (AddressSpace, bool) {
        if sel.root_is_pointer {
            (
                self.get_addr_space_of_ptr_expr(sel.root),
                self.pointee_expr_is_volatile(sel.root),
            )
        } else {
            (
                self.get_addr_space_of_struct_expr(sel.root),
                self.expr_access_is_volatile(sel.root),
            )
        }
    }

    /// The address of the root vector of `sel`, evaluating the root (and
    /// so its side effects: `p++->xy`, `make().zx`) exactly once.
    pub(super) fn ext_vector_selection_base(&mut self, sel: &ExtVectorSelection<'_>) -> Value {
        if sel.root_is_pointer {
            let ptr = self.lower_expr(sel.root);
            self.operand_to_value(ptr)
        } else {
            self.get_struct_base_addr(sel.root)
        }
    }

    /// Resolve member access to get the CType of the field (not just the IrType).
    /// This is needed to check if a field is an array type (for array decay behavior).
    /// Handles both direct (s.field) and pointer (p->field) access.
    pub(super) fn resolve_member_field_ctype_impl(
        &self,
        base_expr: &Expr,
        field_name: &str,
        is_pointer: bool,
    ) -> Option<CType> {
        if let Some((vec_ct, _)) = self.vector_member_lanes(base_expr, field_name, is_pointer) {
            return vec_ct.ext_vector_swizzle_ctype(field_name);
        }
        if let Some(layout) = self.get_member_layout(base_expr, is_pointer) {
            if let Some((_offset, ctype)) =
                layout.field_offset(field_name, &*self.types.borrow_struct_layouts())
            {
                return Some(ctype.clone());
            }
        }
        None
    }

    /// Resolve member access and return full info including CType.
    /// Returns (byte_offset, ir_type, bitfield_info, field_ctype).
    pub(super) fn resolve_member_access_with_ctype(
        &self,
        base_expr: &Expr,
        field_name: &str,
    ) -> (usize, IrType, Option<(u32, u32)>, Option<CType>) {
        self.resolve_member_access_with_ctype_impl(base_expr, field_name, false)
    }

    /// Resolve pointer member access and return full info including CType.
    /// Returns (byte_offset, ir_type, bitfield_info, field_ctype).
    pub(super) fn resolve_pointer_member_access_with_ctype(
        &self,
        base_expr: &Expr,
        field_name: &str,
    ) -> (usize, IrType, Option<(u32, u32)>, Option<CType>) {
        self.resolve_member_access_with_ctype_impl(base_expr, field_name, true)
    }

    fn resolve_member_access_with_ctype_impl(
        &self,
        base_expr: &Expr,
        field_name: &str,
        is_pointer: bool,
    ) -> (usize, IrType, Option<(u32, u32)>, Option<CType>) {
        if let Some((vec_ct, lanes)) = self.vector_member_lanes(base_expr, field_name, is_pointer) {
            let ct = vec_ct.ext_vector_swizzle_ctype(field_name);
            let ir_ty = ct.as_ref().map_or(IrType::I32, IrType::from_ctype);
            let offset = if lanes.len() == 1 {
                lanes[0] * vec_ct.vector_element_storage_size().unwrap_or(0)
            } else {
                0
            };
            return (offset, ir_ty, None, ct);
        }
        if let Some(layout) = self.get_member_layout(base_expr, is_pointer) {
            if let Some(fl) = layout.field_layout(field_name) {
                let ir_ty = IrType::from_ctype(&fl.ty);
                let bf = match (fl.bit_offset, fl.bit_width) {
                    (Some(bo), Some(bw)) => Some((bo, bw)),
                    _ => None,
                };
                return (fl.offset, ir_ty, bf, Some(fl.ty.clone()));
            }
            // Search anonymous struct/union members recursively,
            // preserving bitfield metadata (bit_offset, bit_width).
            if let Some((offset, ctype, bit_offset, bit_width)) =
                layout.field_offset_with_bitfield(field_name, &*self.types.borrow_struct_layouts())
            {
                let bf = match (bit_offset, bit_width) {
                    (Some(bo), Some(bw)) => Some((bo, bw)),
                    _ => None,
                };
                return (offset, IrType::from_ctype(&ctype), bf, Some(ctype.clone()));
            }
        }
        (0, IrType::I32, None, None)
    }

    pub(super) fn get_vla_field_offset(
        &self,
        base_expr: &Expr,
        field_name: &str,
        is_pointer: bool,
    ) -> Option<Value> {
        let fs = self.func_state.as_ref()?;
        let ctype = self.get_expr_ctype(base_expr)?;
        let mut struct_key = None;
        if is_pointer {
            match &ctype {
                CType::Pointer(inner, _) | CType::Array(inner, _) => match &**inner {
                    CType::Struct(k) | CType::Union(k) => struct_key = Some(k.to_string()),
                    _ => {}
                },
                _ => {}
            }
        } else {
            match &ctype {
                CType::Struct(k) | CType::Union(k) => struct_key = Some(k.to_string()),
                _ => {}
            }
        }
        let k = struct_key?;
        let field_key = format!("{k}::{field_name}");
        fs.vla_field_offsets.get(&field_key).copied()
    }

    /// Given a CType that should be a Pointer to a struct, resolve the struct layout.
    /// Handles self-referential structs by looking up the cache when fields are empty.
    /// Also handles array types (e.g., `typedef struct S my_arr[1]` parameters decay
    /// to pointers, so the element type is the pointed-to struct).
    fn resolve_struct_from_pointer_ctype(&self, ctype: &CType) -> Option<RcLayout> {
        match ctype {
            CType::Pointer(inner, _) | CType::Array(inner, _) => {
                self.struct_layout_from_ctype(inner)
            }
            _ => None,
        }
    }

    /// Capture direct array-member bounds once, keyed by member and dimension
    /// ordinal rather than source span (macro expansions may share spans).
    /// Nested dynamically sized element types still take the older path.
    fn capture_direct_vla_fields(
        &mut self,
        fields: &[StructFieldDecl],
    ) -> Option<(Vec<Option<Value>>, Vec<Vec<Option<Operand>>>)> {
        use crate::frontend::parser::ast::DerivedDeclarator;
        fn base(f: &StructFieldDecl) -> &TypeSpecifier {
            let mut ty = &f.type_spec;
            while let TypeSpecifier::Array(inner, _) = ty {
                ty = inner;
            }
            ty
        }
        if !fields.iter().any(|f| self.field_vla_runtime_size_probe(f))
            || fields.iter().any(|f| {
                self.probe_vla_size_from_type_spec(base(f))
                    || (matches!(f.type_spec, TypeSpecifier::Array(..)) && !f.derived.is_empty())
            })
        {
            return None;
        }
        let mut sizes = Vec::with_capacity(fields.len());
        let mut bounds = Vec::with_capacity(fields.len());
        for field in fields {
            let mut dims = Vec::new();
            let mut ty = &field.type_spec;
            while let TypeSpecifier::Array(inner, dim) = ty {
                dims.push(DerivedDeclarator::Array(dim.clone()));
                ty = inner;
            }
            if dims.is_empty() {
                dims.clone_from(&field.derived);
            }
            let array_exprs: Vec<_> = dims
                .iter()
                .filter_map(|d| match d {
                    DerivedDeclarator::Array(expr) => Some(expr.as_deref()),
                    _ => None,
                })
                .collect();
            let mut field_bounds = vec![None; array_exprs.len()];
            // GCC evaluates dimensions from innermost to outermost.
            for (index, expr) in array_exprs.iter().enumerate().rev() {
                if let Some(expr) = expr {
                    if self.expr_as_array_size(expr).is_none() {
                        field_bounds[index] = Some(self.lower_expr(expr));
                    }
                }
            }
            let size = if field.bit_width.is_none() && self.field_vla_runtime_size_probe(field) {
                self.compute_vla_runtime_size_with_bounds(ty, &dims, Some(&field_bounds))
            } else {
                None
            };
            sizes.push(size);
            bounds.push(field_bounds);
        }
        Some((sizes, bounds))
    }

    pub(super) fn compute_vla_field_strides_for_decl(
        &mut self,
        struct_key: &str,
        fields: &[StructFieldDecl],
        captured_bounds: Option<&[Vec<Option<Operand>>]>,
    ) {
        use crate::frontend::parser::ast::DerivedDeclarator;
        use crate::ir::ops::IrBinOp;
        let ptr_int_ty = crate::common::types::target_int_ir_type();
        for (field_index, f) in fields.iter().enumerate() {
            let Some(ref field_name) = f.name else {
                continue;
            };
            let mut dims: Vec<Option<Expr>> = Vec::new();
            let mut curr_ts = &f.type_spec;
            while let TypeSpecifier::Array(inner, dim) = curr_ts {
                dims.push(dim.as_deref().cloned());
                curr_ts = inner.as_ref();
            }
            for d in &f.derived {
                if let DerivedDeclarator::Array(dim) = d {
                    dims.push(dim.as_deref().cloned());
                }
            }
            let mut inner_strides: Vec<Value> = Vec::new();
            let mut elem_size_val: Option<Value> = None;
            if let TypeSpecifier::TypedefName(tname) = curr_ts {
                if let Some(fs) = self.func_state.as_ref() {
                    if let Some(&sz) = fs.vla_typedef_sizes.get(tname) {
                        elem_size_val = Some(sz);
                    }
                    if let Some(istrides) = fs.vla_field_strides.get(tname) {
                        inner_strides = istrides.clone();
                    }
                }
            }
            let elem_size = self.sizeof_type(curr_ts);
            let mut dim_ops: Vec<Option<Operand>> = Vec::new();
            let mut has_vla = elem_size_val.is_some() || !inner_strides.is_empty();
            for (dim_index, dim) in dims.iter().enumerate() {
                if let Some(dim_node) = dim {
                    if let Some(c) = self.expr_as_array_size(dim_node) {
                        dim_ops.push(Some(Operand::Const(IrConst::ptr_int(c as i64))));
                    } else {
                        let op = captured_bounds
                            .and_then(|bounds| bounds[field_index].get(dim_index))
                            .and_then(Clone::clone)
                            .unwrap_or_else(|| self.lower_expr(dim_node));
                        dim_ops.push(Some(op));
                        has_vla = true;
                    }
                } else {
                    dim_ops.push(None);
                }
            }
            if !has_vla {
                continue;
            }
            let n = dim_ops.len();
            let mut strides: Vec<Value> = Vec::with_capacity(n + inner_strides.len());
            for dim_idx in 0..n {
                let mut stride_op = if let Some(esz) = elem_size_val {
                    Operand::Value(esz)
                } else {
                    Operand::Const(IrConst::ptr_int(elem_size as i64))
                };
                for dv in dim_ops.iter().skip(dim_idx + 1) {
                    if let Some(d) = dv {
                        let extended = self.emit_implicit_cast(d.clone(), IrType::I32, ptr_int_ty);
                        let mul =
                            self.emit_binop_val(IrBinOp::Mul, stride_op, extended, ptr_int_ty);
                        stride_op = Operand::Value(mul);
                    }
                }
                let stride_val = self.operand_to_value(stride_op);
                strides.push(stride_val);
            }
            if !inner_strides.is_empty() {
                strides.extend(inner_strides);
            } else if elem_size_val.is_some() {
                let cty = self.type_spec_to_ctype(curr_ts);
                let elem_sz = match &cty {
                    CType::Array(inner, _) | CType::Pointer(inner, _) => inner.size(),
                    _ => 4,
                };
                let c_op = Operand::Const(IrConst::ptr_int(elem_sz as i64));
                let c_val = self.operand_to_value(c_op);
                strides.push(c_val);
            }
            let field_key = format!("{struct_key}::{field_name}");
            self.func_mut()
                .insert_vla_field_strides_scoped(field_key, strides);
        }
    }

    /// Find the first dynamic member's offset in the already-computed static
    /// layout. Earlier members can end before this offset because the VLA
    /// member itself can require padding. Anonymous aggregate members are
    /// disambiguated by their ordinal among other anonymous aggregates.
    pub(super) fn static_vla_member_offset(
        &self,
        fields: &[StructFieldDecl],
        vla_idx: usize,
        layout: &crate::common::types::StructLayout,
    ) -> Option<usize> {
        if let Some(name) = fields[vla_idx].name.as_deref() {
            return layout
                .fields
                .iter()
                .find(|f| f.name == name)
                .map(|f| f.offset);
        }
        let ordinal = fields[..vla_idx]
            .iter()
            .filter(|f| {
                f.name.is_none()
                    && f.bit_width.is_none()
                    && matches!(
                        self.struct_field_ctype(f),
                        CType::Struct(_) | CType::Union(_)
                    )
            })
            .count();
        layout
            .fields
            .iter()
            .filter(|f| f.name.is_empty() && f.bit_width.is_none())
            .nth(ordinal)
            .map(|f| f.offset)
    }

    pub(super) fn compute_vla_field_offsets_for_decl(
        &mut self,
        struct_key: &str,
        fields: &[StructFieldDecl],
        is_packed: bool,
        pragma_pack: Option<usize>,
        layout: &crate::common::types::StructLayout,
        captured_sizes: Option<&[Option<Value>]>,
    ) {
        // Locate the first VLA member. Without one there are no dynamic
        // offsets to record.
        let mut vla_idx = None;
        for (idx, f) in fields.iter().enumerate() {
            if f.bit_width.is_some() {
                continue;
            }
            if self.field_vla_runtime_size_probe(f) {
                vla_idx = Some(idx);
                break;
            }
        }
        let Some(vla_idx) = vla_idx else { return };

        // Seed the dynamic cursor with the VLA member's STATIC offset: every
        // field before it is fixed-size, so the static layout already knows
        // its exact offset — including any bitfields that precede the VLA
        // member. (The previous implementation recomputed the pre-VLA prefix
        // by hand and skipped bitfields, so `struct { unsigned b:3; int
        // i[n]; ... }` started the dynamic walk at 0 instead of 4.)
        let Some(vla_member_static_offset) = self.static_vla_member_offset(fields, vla_idx, layout)
        else {
            return;
        };

        let mut cursor = VlaDynCursor::new(vla_member_static_offset, is_packed);

        for (index, f) in fields.iter().enumerate().skip(vla_idx) {
            let bit_width = f
                .bit_width
                .as_ref()
                .and_then(|bw| self.eval_const_expr(bw).and_then(|c| c.to_u32()));
            if let Some(bw) = bit_width {
                // Bitfield: advance the bit cursor. Offsets of bitfields are
                // not recorded (member access to a bitfield that follows a
                // VLA member keeps the static path — no test exercises it).
                let ct = self.struct_field_ctype(f);
                if bw == 0 {
                    let boundary = self.ctype_align(&ct).max(f.alignment.unwrap_or(1));
                    self.vla_cursor_close_run_for_field(&mut cursor);
                    self.vla_cursor_align(&mut cursor, boundary);
                } else if is_packed || pragma_pack == Some(1) || f.is_packed {
                    self.vla_cursor_bitfield_packed(&mut cursor, bw);
                } else {
                    let unit_size = self.ctype_size(&ct);
                    let unit_align = self.vla_field_effective_align(f, &ct, is_packed, pragma_pack);
                    if unit_size == 0 {
                        continue;
                    }
                    if unit_size <= cursor.guarantee {
                        // Cursor ≡ 0 (mod unit_size) is statically known, so
                        // the SysV straddle test is decidable.
                        self.vla_cursor_bitfield_unit(&mut cursor, bw, unit_size);
                    } else {
                        // Straddle undecidable at compile time: fall back to
                        // one fresh aligned unit per bitfield (self-consistent,
                        // overlap-free).
                        self.vla_cursor_close_run_for_field(&mut cursor);
                        self.vla_cursor_align(&mut cursor, unit_align);
                        self.vla_cursor_add_fixed(&mut cursor, unit_size);
                    }
                }
                continue;
            }
            let ct = self.struct_field_ctype(f);
            let align = self.vla_field_effective_align(f, &ct, is_packed, pragma_pack);
            // Close any open bitfield run and align the cursor to the field.
            self.vla_cursor_close_run_for_field(&mut cursor);
            self.vla_cursor_align(&mut cursor, align);

            // Named field following the VLA member: record its dynamic
            // offset so member access uses it instead of the static layout
            // offset (which treats the VLA member as a zero-size flexible
            // array). This includes subsequent VLA members themselves
            // (pr82210.c: `struct S { T a[size]; int b[size]; }` — b's
            // runtime offset is align_up(a_bytes, alignof(int))).
            if let Some(ref name) = f.name {
                if let Some(off_val) = self.vla_cursor_offset_value(&cursor) {
                    let field_key = format!("{struct_key}::{name}");
                    self.func_mut()
                        .insert_vla_field_offset_scoped(field_key, off_val);
                }
            }
            let field_size = if let Some(sizes) = captured_sizes {
                sizes[index]
            } else {
                self.field_vla_runtime_size(f)
            };
            if let Some(vla_sz) = field_size {
                self.vla_cursor_add_vla(&mut cursor, vla_sz);
                continue;
            }
            let sz = self.ctype_size(&ct);
            self.vla_cursor_add_fixed(&mut cursor, sz);
        }
    }

    /// True when `field` is (or contains) a VLA whose byte size is only
    /// known at runtime. Pure probe: emits no IR.
    pub(super) fn field_vla_runtime_size_probe(&self, field: &StructFieldDecl) -> bool {
        if !field.derived.is_empty()
            && self.probe_vla_runtime_size(&field.type_spec, &field.derived)
        {
            return true;
        }
        self.probe_vla_size_from_type_spec(&field.type_spec)
    }

    fn probe_vla_runtime_size(
        &self,
        type_spec: &TypeSpecifier,
        derived: &[DerivedDeclarator],
    ) -> bool {
        let array_dims: Vec<&Option<Box<Expr>>> = derived
            .iter()
            .filter_map(|d| {
                if let DerivedDeclarator::Array(size) = d {
                    Some(size)
                } else {
                    None
                }
            })
            .collect();
        if array_dims.is_empty() {
            return self.probe_vla_size_from_type_spec(type_spec);
        }
        // Non-constant dimension → VLA.
        for expr in array_dims.iter().copied().flatten() {
            if self.expr_as_array_size(expr).is_none() {
                return true;
            }
        }
        // All dimensions constant, but the element type may still be a
        // VLA-member struct (or a VLA typedef).
        self.probe_vla_size_from_type_spec(type_spec)
    }

    fn probe_vla_size_from_type_spec(&self, type_spec: &TypeSpecifier) -> bool {
        match type_spec {
            TypeSpecifier::TypedefName(name) => {
                if let Some(fs) = self.func_state.as_ref() {
                    if fs.vla_typedef_sizes.contains_key(name) {
                        return true;
                    }
                }
                // typedef of a struct with VLA members: the struct's size was
                // recorded under its key when the type was defined.
                if let Some(ct) = self.types.typedefs.get(name) {
                    match ct {
                        CType::Struct(key) | CType::Union(key) => {
                            if let Some(fs) = self.func_state.as_ref() {
                                if fs.vla_typedef_sizes.contains_key(key.as_ref()) {
                                    return true;
                                }
                            }
                        }
                        CType::Array(_, None) => return true,
                        _ => {}
                    }
                }
                false
            }
            TypeSpecifier::Struct(Some(tag), .., _) | TypeSpecifier::Union(Some(tag), .., _) => {
                let key = if matches!(type_spec, TypeSpecifier::Union(..)) {
                    format!("union.{}", tag)
                } else {
                    format!("struct.{}", tag)
                };
                self.func_state
                    .as_ref()
                    .is_some_and(|fs| fs.vla_typedef_sizes.contains_key(&key))
            }
            TypeSpecifier::Struct(_, Some(fields), ..)
            | TypeSpecifier::Union(_, Some(fields), .., _) => fields.iter().any(|f| {
                if f.bit_width.is_some() {
                    return false;
                }
                if !f.derived.is_empty() && self.probe_vla_runtime_size(&f.type_spec, &f.derived) {
                    return true;
                }
                self.probe_vla_size_from_type_spec(&f.type_spec)
            }),
            TypeSpecifier::Typeof(expr, _) => {
                // Mirror compute_vla_size_from_type_spec: typeof(vla_local)
                // is dynamic iff the local is a VLA with a runtime size.
                if let Expr::Identifier(name, _) = &**expr {
                    if let Some(info) = self.func_state.as_ref().and_then(|fs| fs.locals.get(name))
                    {
                        return info.vla_size.is_some();
                    }
                }
                false
            }
            TypeSpecifier::Array(inner, Some(size_expr)) => {
                self.expr_as_array_size(size_expr).is_none()
                    || self.probe_vla_size_from_type_spec(inner)
            }
            TypeSpecifier::Array(_, None) => true,
            _ => false,
        }
    }

    /// Effective alignment of a struct field for the dynamic VLA cursor,
    /// mirroring `StructLayoutBuilder::compute_field_alignment`: a per-field
    /// `packed` forces 1 unless explicitly aligned; an explicit `aligned(N)`
    /// overrides record-level packed, but remains capped by pragma pack
    /// (pr82210.c: `__attribute__((aligned(16))) struct T { short c; }
    /// a[size];` gives the member 16-byte alignment — the struct's size
    /// rounds to 16 even though the member's runtime span does not); a
    /// record-level `packed` or `#pragma pack` caps the natural alignment.
    pub(super) fn vla_field_effective_align(
        &self,
        f: &StructFieldDecl,
        ct: &CType,
        is_packed: bool,
        pragma_pack: Option<usize>,
    ) -> usize {
        let natural = self
            .typedef_alignment_for_type_spec(&f.type_spec)
            .copied()
            .unwrap_or_else(|| self.ctype_align(ct))
            .max(1);
        let explicit = crate::common::types::strictest_alignment([
            f.alignment,
            f.alignas_type.as_ref().map(|ts| self.alignof_type(ts)),
        ]);
        let alignment = if f.is_packed {
            explicit.unwrap_or(1)
        } else if let Some(explicit) = explicit {
            natural.max(explicit)
        } else if is_packed {
            1
        } else {
            natural
        };
        pragma_pack.map_or(alignment, |cap| alignment.min(cap.max(1)))
    }

    /// Packed bitfield placement: bits accumulate contiguously with no
    /// storage-unit constraint (GCC packed-bitfield semantics).
    pub(super) fn vla_cursor_bitfield_packed(&mut self, cursor: &mut VlaDynCursor, bw: u32) {
        if bw == 0 {
            // Zero-width packed: round up to the next byte boundary. (The
            // type-alignment forcing of a packed `T :0` is applied by the
            // caller, which knows the type.)
            self.vla_cursor_close_run_for_field(cursor);
            return;
        }
        if !cursor.run_open {
            cursor.run_open = true;
            cursor.run_bits = 0;
        }
        cursor.run_bits += bw;
    }

    /// Unpacked bitfield placement with a decidable straddle rule: the field
    /// must fit inside one `unit_size`-byte storage unit; a straddling field
    /// starts a fresh unit. Requires cursor ≡ 0 (mod unit_size) at run start
    /// (guaranteed by the caller checking `unit_size <= cursor.guarantee`).
    pub(super) fn vla_cursor_bitfield_unit(
        &mut self,
        cursor: &mut VlaDynCursor,
        bw: u32,
        unit_size: usize,
    ) {
        if !cursor.run_open {
            cursor.run_open = true;
            cursor.run_bits = 0;
        }
        let unit_bits = (unit_size * 8) as u32;
        let unit_rel = cursor.run_bits % unit_bits;
        if unit_rel + bw > unit_bits {
            // Straddle: start the next unit.
            cursor.run_bits += unit_bits - unit_rel;
        }
        cursor.run_bits += bw;
    }

    /// Close an open bitfield run so a byte-addressed field can follow.
    /// Packed: next byte after the last bit. Unpacked: same rounding (the
    /// caller then aligns to the field's alignment).
    pub(super) fn vla_cursor_close_run_for_field(&mut self, cursor: &mut VlaDynCursor) {
        if !cursor.run_open {
            return;
        }
        let bytes = ((cursor.run_bits + 7) / 8) as usize;
        cursor.post += bytes;
        cursor.guarantee = gcd_usize(cursor.guarantee, bytes.max(1));
        cursor.run_open = false;
        cursor.run_bits = 0;
    }

    /// Close an open bitfield run at the END of the struct: the size extends
    /// to the end of the last storage unit (GCC: `struct {unsigned b:1;}` is
    /// 4 bytes, not 1). `last_unit` is the last bitfield's storage size;
    /// packed structs round to a byte instead.
    pub(super) fn vla_cursor_close_run_for_size(
        &mut self,
        cursor: &mut VlaDynCursor,
        last_unit: usize,
    ) {
        if !cursor.run_open {
            return;
        }
        if cursor.packed {
            let bytes = ((cursor.run_bits + 7) / 8) as usize;
            cursor.post += bytes;
            cursor.guarantee = gcd_usize(cursor.guarantee, bytes.max(1));
        } else {
            let unit = last_unit.max(1);
            let units = (cursor.run_bits as usize).div_ceil(unit * 8);
            cursor.post += units * unit;
            cursor.guarantee = gcd_usize(cursor.guarantee, unit);
        }
        cursor.run_open = false;
        cursor.run_bits = 0;
    }

    /// Align the byte cursor up to `align` (no-op when already guaranteed).
    pub(super) fn vla_cursor_align(&mut self, cursor: &mut VlaDynCursor, align: usize) {
        if align <= 1 {
            return;
        }
        if align <= cursor.guarantee {
            return; // cursor is already ≡ 0 (mod align)
        }
        let mask = (align - 1) as i64;
        match cursor.runtime.take() {
            Some(rt) => {
                // Fold the static prefix into the runtime value, align the
                // sum, and restart the static tail at zero.
                let v = if cursor.post > 0 {
                    self.emit_binop_val(
                        crate::ir::ops::IrBinOp::Add,
                        Operand::Value(rt),
                        Operand::Const(IrConst::ptr_int(cursor.post as i64)),
                        crate::common::types::target_int_ir_type(),
                    )
                } else {
                    rt
                };
                let ty = crate::common::types::target_int_ir_type();
                let added = self.emit_binop_val(
                    crate::ir::ops::IrBinOp::Add,
                    Operand::Value(v),
                    Operand::Const(IrConst::ptr_int(mask)),
                    ty,
                );
                let aligned = self.emit_binop_val(
                    crate::ir::ops::IrBinOp::And,
                    Operand::Value(added),
                    Operand::Const(IrConst::ptr_int(!mask)),
                    ty,
                );
                cursor.runtime = Some(aligned);
                cursor.post = 0;
            }
            None => {
                cursor.post = (cursor.post + align - 1) & !(align - 1);
            }
        }
        cursor.guarantee = align;
    }

    /// Add a runtime-sized contribution (a VLA member's byte size).
    ///
    /// The cursor's alignment guarantee drops to 1: a VLA member's runtime
    /// size carries no statically decidable divisibility in general — its
    /// element may itself be dynamically sized (arrays of VLA-member
    /// structs), and a member alignment attribute (e.g.
    /// `__attribute__((aligned(16))) struct T a[size];`) raises the member's
    /// OFFSET alignment without constraining its runtime SIZE at all
    /// (gcc.c-torture/execute pr82210.c: sizeof(struct T) = 2, so a[15]
    /// spans 30 bytes — not a multiple of the member's 16-byte alignment).
    /// The worst case costs one runtime align-up for the first post-VLA
    /// field; soundness comes first.
    pub(super) fn vla_cursor_add_vla(&mut self, cursor: &mut VlaDynCursor, sz: Value) {
        match cursor.runtime.take() {
            Some(rt) => {
                let v = if cursor.post > 0 {
                    self.emit_binop_val(
                        crate::ir::ops::IrBinOp::Add,
                        Operand::Value(rt),
                        Operand::Const(IrConst::ptr_int(cursor.post as i64)),
                        crate::common::types::target_int_ir_type(),
                    )
                } else {
                    rt
                };
                let added = self.emit_binop_val(
                    crate::ir::ops::IrBinOp::Add,
                    Operand::Value(v),
                    Operand::Value(sz),
                    crate::common::types::target_int_ir_type(),
                );
                cursor.runtime = Some(added);
                cursor.post = 0;
            }
            None => {
                cursor.runtime = Some(sz);
            }
        }
        cursor.guarantee = 1;
    }

    /// Add a fixed-size contribution (a non-bitfield field's byte size).
    pub(super) fn vla_cursor_add_fixed(&mut self, cursor: &mut VlaDynCursor, d: usize) {
        if d == 0 {
            return;
        }
        cursor.post += d;
        cursor.guarantee = gcd_usize(cursor.guarantee.max(1), d);
    }

    /// Materialize the current byte cursor as an IR value, if it has any
    /// runtime component. Pure in the `None` case (compile-time-only cursor);
    /// the `Some` case emits one Add when a static tail is pending.
    pub(super) fn vla_cursor_offset_value(&mut self, cursor: &VlaDynCursor) -> Option<Value> {
        let rt = cursor.runtime?;
        let ty = crate::common::types::target_int_ir_type();
        Some(if cursor.post > 0 {
            self.emit_binop_val(
                crate::ir::ops::IrBinOp::Add,
                Operand::Value(rt),
                Operand::Const(IrConst::ptr_int(cursor.post as i64)),
                ty,
            )
        } else {
            rt
        })
    }

    /// Total byte size accumulated by the cursor, as an IR value. Unlike
    /// [`Lowerer::vla_cursor_offset_value`] this also materializes a pure
    /// constant cursor (used for the sizeof walk, where the trailing
    /// alignment rounding needs an operand either way).
    pub(super) fn vla_cursor_total(&mut self, cursor: &VlaDynCursor) -> Operand {
        let ty = crate::common::types::target_int_ir_type();
        match cursor.runtime {
            Some(rt) => {
                if cursor.post > 0 {
                    Operand::Value(self.emit_binop_val(
                        crate::ir::ops::IrBinOp::Add,
                        Operand::Value(rt),
                        Operand::Const(IrConst::ptr_int(cursor.post as i64)),
                        ty,
                    ))
                } else {
                    Operand::Value(rt)
                }
            }
            None => Operand::Const(IrConst::ptr_int(cursor.post as i64)),
        }
    }
}
