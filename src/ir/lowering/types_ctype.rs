//! CType conversion for the lowerer.
//!
//! Bidirectional conversion between TypeSpecifier and CType, function
//! pointer parameter handling, struct/union-to-CType conversion, and
//! the TypeConvertContext trait implementation.

use super::lower::Lowerer;
use crate::common::source::Span;
use crate::common::type_builder;
use crate::common::types::{
    AddressSpace, CType, PtrQuals, StructField, StructLayout, max_object_bytes,
};
use crate::frontend::parser::ast::{
    DerivedDeclarator, EnumVariant, Expr, ParamDecl, StructFieldDecl, TypeSpecifier,
};

impl Lowerer {
    /// Convert a CType back to a TypeSpecifier (for typeof and __auto_type resolution).
    pub(super) fn ctype_to_type_spec(ctype: &CType) -> TypeSpecifier {
        match ctype {
            CType::Void => TypeSpecifier::Void,
            CType::NullPtr => TypeSpecifier::NullPtrT,
            CType::Bool => TypeSpecifier::Bool,
            CType::Char => TypeSpecifier::Char,
            CType::SChar => TypeSpecifier::SignedChar,
            CType::UChar => TypeSpecifier::UnsignedChar,
            CType::PlainUChar => TypeSpecifier::PlainUnsignedChar,
            CType::Short => TypeSpecifier::Short,
            CType::UShort => TypeSpecifier::UnsignedShort,
            CType::Int => TypeSpecifier::Int,
            CType::UInt => TypeSpecifier::UnsignedInt,
            CType::Long => TypeSpecifier::Long,
            CType::ULong => TypeSpecifier::UnsignedLong,
            CType::LongLong => TypeSpecifier::LongLong,
            CType::ULongLong => TypeSpecifier::UnsignedLongLong,
            CType::Int128 => TypeSpecifier::Int128,
            CType::UInt128 => TypeSpecifier::UnsignedInt128,
            CType::Float => TypeSpecifier::Float,
            CType::Double => TypeSpecifier::Double,
            CType::LongDouble => TypeSpecifier::LongDouble,
            CType::Float128 => TypeSpecifier::Float128,
            CType::Float16 => TypeSpecifier::Float16,
            CType::BFloat16 => TypeSpecifier::BFloat16,
            CType::Decimal32 => TypeSpecifier::Decimal32,
            CType::Decimal64 => TypeSpecifier::Decimal64,
            CType::Decimal128 => TypeSpecifier::Decimal128,
            CType::ComplexFloat => TypeSpecifier::ComplexFloat,
            CType::ComplexDouble => TypeSpecifier::ComplexDouble,
            CType::ComplexLongDouble => TypeSpecifier::ComplexLongDouble,
            CType::Pointer(inner, ptr_quals) => {
                // Special case: Pointer(Function(...)) -> FunctionPointer TypeSpecifier
                // This preserves function pointer type info through the CType -> TypeSpecifier
                // roundtrip, which is critical for typeof on function pointer variables.
                // Without this, typeof(func_ptr_var) would lose the function type and produce
                // Pointer(Int), causing local variables to be misidentified as extern symbols.
                if let CType::Function(ft) = inner.as_ref() {
                    let ret_ts = Self::ctype_to_type_spec(&ft.return_type);
                    let param_decls: Vec<ParamDecl> = ft
                        .params
                        .iter()
                        .map(|(cty, name)| ParamDecl {
                            type_spec: Self::ctype_to_type_spec(cty),
                            name: name.clone(),
                            alignment: None,
                            alignas_type: None,
                            fptr_params: None,
                            fptr_variadic: false,
                            fptr_has_prototype: false,
                            fptr_calling_convention:
                                crate::common::types::CallingConvention::Default,
                            is_const: false,
                            is_volatile: false,
                            is_atomic: false,
                            is_restrict: false,
                            vla_size_exprs: Vec::new(),
                            decayed_array: false,
                            fptr_inner_ptr_depth: 0,
                            pointer_depth: 0,
                            pointer_const: false,
                            pointer_quals: Vec::new(),
                            base_restrict: false,
                            paren_star_quals: Vec::new(),
                            adjusted_cvr: 0,
                        })
                        .collect();
                    TypeSpecifier::FunctionPointer(
                        Box::new(ret_ts),
                        param_decls,
                        ft.variadic,
                        ft.has_prototype,
                        ft.calling_convention,
                    )
                } else {
                    TypeSpecifier::Pointer(
                        Box::new(Self::ctype_to_type_spec(inner)),
                        ptr_quals.space,
                    )
                }
            }
            CType::Array(elem, size) => TypeSpecifier::Array(
                Box::new(Self::ctype_to_type_spec(elem)),
                size.map(|s| {
                    Box::new(Expr::IntLiteral(
                        s as i64,
                        crate::common::source::Span::dummy(),
                    ))
                }),
            ),
            CType::Struct(key) => {
                // Extract tag name from key (e.g., "struct.Foo" -> "Foo")
                // For anonymous structs (key like "__anon_struct_N"), use the
                // full key as the tag so get_struct_layout_for_type can find it.
                if let Some(tag) = key.strip_prefix("struct.") {
                    TypeSpecifier::Struct(
                        Some(tag.to_string()),
                        None,
                        false,
                        None,
                        None,
                        None,
                        false,
                        Span::dummy(),
                    )
                } else {
                    TypeSpecifier::Struct(
                        Some(key.to_string()),
                        None,
                        false,
                        None,
                        None,
                        None,
                        false,
                        Span::dummy(),
                    )
                }
            }
            CType::Union(key) => {
                // Extract tag name from key (e.g., "union.Bar" -> "Bar")
                // For anonymous unions (key like "__anon_struct_N"), use the
                // full key as the tag so get_struct_layout_for_type can find it.
                if let Some(tag) = key.strip_prefix("union.") {
                    TypeSpecifier::Union(
                        Some(tag.to_string()),
                        None,
                        false,
                        None,
                        None,
                        None,
                        Span::dummy(),
                    )
                } else {
                    TypeSpecifier::Union(
                        Some(key.to_string()),
                        None,
                        false,
                        None,
                        None,
                        None,
                        Span::dummy(),
                    )
                }
            }
            CType::Enum(et) => TypeSpecifier::Enum(
                et.name.clone(),
                None,
                et.is_packed,
                et.fixed
                    .as_deref()
                    .map(|t| Box::new(Self::ctype_to_type_spec(t))),
                Span::dummy(),
            ),
            CType::Function(ft) => {
                // Bare function type — NOT a pointer. Use BareFunction so that
                // typeof(func_name) preserves the function type without adding a
                // pointer level. FunctionPointer already includes a pointer wrapper.
                let ret_ts = Self::ctype_to_type_spec(&ft.return_type);
                let param_decls: Vec<ParamDecl> = ft
                    .params
                    .iter()
                    .map(|(cty, name)| ParamDecl {
                        type_spec: Self::ctype_to_type_spec(cty),
                        name: name.clone(),
                        alignment: None,
                        alignas_type: None,
                        fptr_params: None,
                        fptr_variadic: false,
                        fptr_has_prototype: false,
                        fptr_calling_convention: crate::common::types::CallingConvention::Default,
                        is_const: false,
                        is_volatile: false,
                        is_atomic: false,
                        is_restrict: false,
                        vla_size_exprs: Vec::new(),
                        decayed_array: false,
                        fptr_inner_ptr_depth: 0,
                        pointer_depth: 0,
                        pointer_const: false,
                        pointer_quals: Vec::new(),
                        base_restrict: false,
                        paren_star_quals: Vec::new(),
                        adjusted_cvr: 0,
                    })
                    .collect();
                TypeSpecifier::BareFunction(
                    Box::new(ret_ts),
                    param_decls,
                    ft.variadic,
                    ft.has_prototype,
                    ft.calling_convention,
                )
            }
            // Every caller resolves `typeof`, `__auto_type` or a typedef, so
            // a vector must round-trip as a vector: collapsing it to its lane
            // type declared `__typeof__(v) a;` / `__auto_type a = v;` as a
            // scalar (sizeof 8 for a 16-byte vector) and miscompiled `a[i]`.
            CType::Vector(elem, total_bytes) => {
                TypeSpecifier::Vector(Box::new(Self::ctype_to_type_spec(elem)), *total_bytes)
            }
            CType::ExtVector(elem, layout) => {
                TypeSpecifier::ExtVector(Box::new(Self::ctype_to_type_spec(elem)), layout.lanes)
            }
        }
    }

    /// Build the CType for a function parameter, correctly handling function
    /// pointer parameters (both explicit syntax and typedef'd).
    ///
    /// For explicit function pointer params like `void (*callback)(int, int)`,
    /// the parser sets `fptr_params` to Some(...) and we build
    /// CType::Pointer(CType::Function(...)).
    ///
    /// For typedef'd function pointer params like `lua_Alloc f`, the parser
    /// doesn't set `fptr_params` (the function pointer nature is hidden in the
    /// typedef). We detect this by checking if the resolved type spec has
    /// DerivedDeclarator::FunctionPointer info stored in function_typedefs or
    /// by checking the original typedef declaration.
    pub(super) fn param_ctype(&self, param: &crate::frontend::parser::ast::ParamDecl) -> CType {
        // The type-specifier resolver shared by every builder call below. A
        // closure (not a method reference) because `param_decl_to_ctype_with`
        // takes `&dyn Fn`, and one binding keeps both call sites identical.
        let resolve = |ts: &TypeSpecifier| self.type_spec_to_ctype(ts);

        // Case 1: explicit function pointer syntax — the parser recorded the
        // parenthesised declarator's parameter list in `fptr_params`.
        //
        // There is exactly ONE parameter builder: `param_decl_to_ctype_with`.
        // It knows the parser's contract (type_spec carries one Pointer per
        // declarator star — the parenthesised group's own stars AND any
        // leading stars, which qualify the RETURN pointer), so it peels
        // `fptr_inner_ptr_depth.max(1)` layers for the return type and
        // re-wraps `1..depth` of them around the function type.
        //
        // This arm used to re-derive that arithmetic locally, and the two
        // derivations disagreed at depth >= 2: `long (**op)(int)` (the
        // `ahash_do_req_chain` shape) came out as a function RETURNING
        // `long *` and lost the outer pointer. Resolving through the shared
        // builder is what makes a parameter declared directly and the same
        // parameter declared through a typedef the same CType — which is what
        // `__builtin_types_compatible_p` and `_Generic` observe.
        if param.fptr_params.is_some() {
            return type_builder::param_decl_to_ctype_with(&resolve, param);
        }

        // Case 2: typedef'd function pointer (e.g., lua_Alloc f)
        // Check if the parameter's type resolves to a typedef that was
        // declared as a function pointer typedef
        if let TypeSpecifier::TypedefName(tname) = &param.type_spec {
            if self.is_typedef_function_pointer(tname) {
                // Build the full function pointer CType from the typedef info
                if let Some(fptr_ctype) = self.build_function_pointer_ctype_from_typedef(tname) {
                    return fptr_ctype;
                }
            }

            // Case 3: bare function typedef (e.g., `typedef int filler_t(void*, void*);`
            // used as parameter `filler_t filler`). Per C11 6.7.6.3p8, a parameter of
            // function type is adjusted to pointer-to-function type.
            if let Some(fti) = self.types.function_typedefs.get(tname).cloned() {
                let return_ctype = self.type_spec_to_ctype(&fti.return_type);
                // Same builder as every other parameter position: a bare
                // function typedef's parameters may themselves be function
                // pointers or arrays, and those live in `ParamDecl::fptr_params`,
                // not in `type_spec`.
                let param_types: Vec<(CType, Option<String>)> = fti
                    .params
                    .iter()
                    .map(|p| {
                        let ty = type_builder::param_decl_to_ctype_with(&resolve, p);
                        (ty, p.name.clone())
                    })
                    .collect();
                let func_type = CType::Function(Box::new(crate::common::types::FunctionType {
                    calling_convention: fti.calling_convention,
                    return_type: return_ctype,
                    params: param_types,
                    variadic: fti.variadic,
                    has_prototype: fti.has_prototype,
                }));
                return CType::Pointer(Box::new(func_type), PtrQuals::GENERIC);
            }
        }

        // Default: use the standard type_spec_to_ctype, then apply parameter adjustments.
        let ctype = self.type_spec_to_ctype(&param.type_spec);
        // C11 6.7.6.3p7: "A declaration of a parameter as 'array of type' shall be
        // adjusted to 'qualified pointer to type'". This handles typedef'd array types
        // like `typedef struct S name[1]` used as function parameters.
        if let CType::Array(elem, _) = ctype {
            return CType::Pointer(elem, PtrQuals::GENERIC);
        }
        ctype
    }

    /// Check if a typedef name refers to a function pointer type.
    /// This handles typedefs like `typedef void *(*lua_Alloc)(void *, ...)`.
    fn is_typedef_function_pointer(&self, tname: &str) -> bool {
        // Check if the typedef's resolved type is a Pointer AND the original
        // typedef had a FunctionPointer derived declarator.
        // We track this via function_typedefs which stores function type info
        // for both bare function typedefs and function pointer typedefs.
        //
        // However, function_typedefs only stores bare function typedefs
        // (typedef int func_t(int)), not function pointer typedefs.
        // For function pointer typedefs, we check the resolved typedef: if it's
        // a Pointer type and the original declaration context implies function pointer.
        //
        // Heuristic: if the typedef resolves to Pointer(X) and there's also a
        // function_typedefs entry, it was a function pointer typedef. But this
        // isn't reliable. Instead, track function pointer typedefs explicitly.
        self.types.func_ptr_typedefs.contains(tname)
    }

    /// Build a CType::Pointer(CType::Function(...)) from a function pointer typedef.
    fn build_function_pointer_ctype_from_typedef(&self, tname: &str) -> Option<CType> {
        // Look up the stored function pointer typedef info
        if let Some(fti) = self.types.func_ptr_typedef_info.get(tname) {
            let return_ctype = self.type_spec_to_ctype(&fti.return_type);
            // Each parameter resolves through the ONE parameter builder
            // (`param_decl_to_ctype_with`), never through its type specifier
            // alone.  A function-pointer typedef commonly has parameters that
            // are themselves function pointers -- `typedef int (*fp_t)(int
            // (*)(unsigned int), int[3])`, the shape every kernel callback
            // table uses -- and their type lives in `ParamDecl::fptr_params`,
            // not in `type_spec`.  Resolving the specifier alone typed such a
            // parameter as its first token (`int *`), so
            // `__builtin_types_compatible_p(fp_t, int (*)(int (*)(unsigned
            // int), int *))` answered 0 for two identical types.
            let param_types: Vec<(CType, Option<String>)> = fti
                .params
                .iter()
                .map(|p| {
                    (
                        crate::common::type_builder::param_decl_to_ctype_with(
                            &|ts| self.type_spec_to_ctype(ts),
                            p,
                        ),
                        p.name.clone(),
                    )
                })
                .collect();
            let func_type = CType::Function(Box::new(crate::common::types::FunctionType {
                calling_convention: fti.calling_convention,
                return_type: return_ctype,
                params: param_types,
                variadic: fti.variadic,
                has_prototype: fti.has_prototype,
            }));
            return Some(CType::Pointer(Box::new(func_type), PtrQuals::GENERIC));
        }
        None
    }

    /// Convert a TypeSpecifier to CType (for struct layout computation).
    /// Delegates to the shared `TypeConvertContext::resolve_type_spec_to_ctype` default
    /// method, which handles all 22 primitive types and delegates struct/union/enum/typedef
    /// to lowering-specific trait methods.
    pub(super) fn type_spec_to_ctype(&self, ts: &TypeSpecifier) -> CType {
        use crate::common::type_builder::TypeConvertContext;
        self.resolve_type_spec_to_ctype(ts)
    }

    /// Convert a struct or union TypeSpecifier to CType.
    /// `is_union` selects between struct and union semantics.
    /// `is_packed` indicates __attribute__((packed)).
    /// `pragma_pack` is the #pragma pack(N) alignment, if any.
    fn struct_or_union_to_ctype(
        &self,
        name: &Option<String>,
        fields: &Option<Vec<StructFieldDecl>>,
        is_union: bool,
        is_packed: bool,
        pragma_pack: Option<usize>,
        struct_aligned: Option<usize>,
        reverse_sso: bool,
    ) -> CType {
        let prefix = if is_union { "union" } else { "struct" };
        let wrap = |key: String| -> CType {
            if is_union {
                CType::Union(key.into())
            } else {
                CType::Struct(key.into())
            }
        };
        // __attribute__((packed)) forces alignment 1; #pragma pack(N) caps to N.
        let max_field_align = if is_packed { Some(1) } else { pragma_pack };

        if let Some(fs) = fields {
            // Inline definition with fields: check if register_struct_type already
            // inserted the definitive layout for this named struct/union.
            // If so, skip re-computing and re-inserting (which would corrupt the
            // scope undo-log with a redundant shadow entry).
            // Only skip when the existing layout has fields (not a forward-declaration stub).
            let anon_key = if name.is_none() {
                let key = (
                    fs.as_ptr() as usize,
                    is_union,
                    is_packed,
                    pragma_pack,
                    struct_aligned,
                    reverse_sso,
                );
                if let Some(cached) = self.types.get_anon_record_ctype(key) {
                    return cached;
                }
                Some(key)
            } else {
                None
            };
            if let Some(tag) = name {
                let cache_key = format!("{}.{}", prefix, tag);
                if let Some(existing) = self.types.borrow_struct_layouts().get(&cache_key) {
                    if !existing.fields.is_empty() {
                        let result = wrap(cache_key.clone());
                        self.types
                            .ctype_cache
                            .borrow_mut()
                            .insert(cache_key, result.clone());
                        return result;
                    }
                }
            }
            let struct_fields: Vec<StructField> = fs
                .iter()
                .filter_map(|f| {
                    let bit_width = f
                        .bit_width
                        .as_ref()
                        .and_then(|bw| self.eval_const_expr(bw).and_then(|c| c.to_u32()));
                    // An enum bit-field has the enum's compatible integer type
                    // (`unsigned int` unless an enumerator is negative, GCC and
                    // Clang alike), which `struct_field_ctype` already resolves.
                    let ty = self.struct_field_ctype(f);
                    // C11 6.7.2.1p13: an unnamed member must be a struct/union type.
                    // An unnamed non-aggregate (no name, no bit-width) is a constraint
                    // violation that GCC ignores entirely (warning: "declaration does
                    // not declare anything"); it must not occupy layout space or
                    // consume initializer values (Regehr yarpgen
                    // regress_unnamed_nonaggregate_struct_member).
                    if f.name.is_none()
                        && bit_width.is_none()
                        && !matches!(ty, CType::Struct(_) | CType::Union(_))
                    {
                        return None;
                    }
                    let alignment = crate::common::types::strictest_alignment([
                        f.alignment,
                        f.alignas_type.as_ref().map(|ts| self.alignof_type(ts)),
                    ]);
                    // A typedef-level `aligned` REPLACES the type's alignment
                    // (it may lower it); see `StructField::type_align`.
                    let type_align = self.typedef_alignment_for_type_spec(&f.type_spec).copied();
                    Some(StructField {
                        own_cvr: None,
                        written_typedef: crate::common::qualifiers::written_typedef(&f.type_spec),
                        name: f.name.clone().unwrap_or_default(),
                        ty,
                        bit_width,
                        alignment,
                        type_align,
                        is_packed: f.is_packed,
                        base_volatile: f.base_volatile,
                        base_const: crate::common::qualifiers::type_name_const_base(
                            &f.type_spec,
                            f.base_const,
                            self,
                        ),
                        object_volatile: f.object_volatile,
                        object_const: f.object_const,
                        counted_by: f.counted_by.clone(),
                        pointer_quals: crate::common::type_builder::declarator_pointer_quals(
                            &f.derived,
                        ),
                    })
                })
                .collect();
            let mut layout = if is_union {
                StructLayout::for_union_with_packing(
                    &struct_fields,
                    max_field_align,
                    pragma_pack,
                    &*self.types.borrow_struct_layouts(),
                    reverse_sso,
                )
            } else {
                StructLayout::for_struct_with_packing(
                    &struct_fields,
                    max_field_align,
                    pragma_pack,
                    &*self.types.borrow_struct_layouts(),
                    reverse_sso,
                )
            };
            // Apply struct-level __attribute__((aligned(N))): sets minimum alignment
            layout.apply_struct_aligned(struct_aligned);
            let key = if let Some(tag) = name {
                format!("{}.{}", prefix, tag)
            } else {
                let id = self.types.next_anon_struct_id();
                format!("__anon_struct_{}", id)
            };
            self.types
                .insert_struct_layout_scoped_from_ref(&key, layout);
            let result = wrap(key.clone());
            if let Some(akey) = anon_key {
                self.types.insert_anon_record_ctype(akey, result.clone());
            } else {
                self.types.invalidate_ctype_cache_scoped_from_ref(&key);
                self.types
                    .ctype_cache
                    .borrow_mut()
                    .insert(key, result.clone());
            }
            result
        } else if let Some(tag) = name {
            // If the tag is already an anonymous struct/union key (e.g. from
            // typeof resolution via ctype_to_type_spec), use it directly instead
            // of prepending the struct/union prefix. This avoids creating a
            // mismatched key like "struct.__anon_struct_N" when the real layout
            // is stored at "__anon_struct_N".
            let key = if tag.starts_with("__anon_struct_") || tag.starts_with("__anon_union_") {
                tag.clone()
            } else {
                format!("{}.{}", prefix, tag)
            };
            // Check cache first
            if let Some(cached) = self.types.ctype_cache.borrow().get(&key) {
                return cached.clone();
            }
            // Forward declaration: insert an empty layout if not already present
            if self.types.borrow_struct_layouts().get(&key).is_none() {
                let empty_layout = StructLayout {
                    is_complete: false,
                    fields: Vec::new(),
                    size: 0,
                    align: 1,
                    is_union,
                    is_transparent_union: false,
                    requires_designators: false,
                    reverse_sso,
                    user_align: false,
                    member_align: 1,
                };
                self.types.insert_struct_layout_from_ref(&key, empty_layout);
            }
            let result = wrap(key.clone());
            self.types
                .ctype_cache
                .borrow_mut()
                .insert(key, result.clone());
            result
        } else {
            // Anonymous forward declaration (no name, no fields)
            let id = self.types.next_anon_struct_id();
            let key = format!("__anon_struct_{}", id);
            let empty_layout = StructLayout {
                is_complete: false,
                fields: Vec::new(),
                size: 0,
                align: 1,
                is_union,
                is_transparent_union: false,
                requires_designators: false,
                reverse_sso,
                user_align: false,
                member_align: 1,
            };
            self.types.insert_struct_layout_from_ref(&key, empty_layout);
            wrap(key)
        }
    }

    fn wrap_field_spec_base(spec: &TypeSpecifier, bytes: usize) -> TypeSpecifier {
        match spec {
            TypeSpecifier::Pointer(inner, space) => {
                TypeSpecifier::Pointer(Box::new(Self::wrap_field_spec_base(inner, bytes)), *space)
            }
            TypeSpecifier::Array(inner, n) => TypeSpecifier::Array(
                Box::new(Self::wrap_field_spec_base(inner, bytes)),
                n.clone(),
            ),
            _ => TypeSpecifier::Vector(Box::new(spec.clone()), bytes),
        }
    }

    /// Get the CType for a struct field declaration, accounting for derived declarators
    /// and any deferred `vector_size_expr` attribute.
    pub(super) fn struct_field_ctype(&self, f: &StructFieldDecl) -> CType {
        let deferred_bytes = f
            .vector_size_expr
            .as_deref()
            .and_then(|e| self.eval_const_expr(e))
            .and_then(|c| self.const_to_i64(&c))
            .and_then(|v| usize::try_from(v).ok());
        let owned_spec;
        let spec: &TypeSpecifier = match deferred_bytes {
            Some(bytes) => {
                owned_spec = Self::wrap_field_spec_base(&f.type_spec, bytes);
                &owned_spec
            }
            None => &f.type_spec,
        };
        if f.derived.is_empty() {
            self.type_spec_to_ctype(spec)
        } else {
            self.build_full_ctype(spec, &f.derived)
        }
    }

    /// Build a full CType from a TypeSpecifier and DerivedDeclarator chain.
    /// Delegates to the shared type_builder module for canonical inside-out
    /// declarator application logic.
    pub(super) fn build_full_ctype(
        &self,
        type_spec: &TypeSpecifier,
        derived: &[DerivedDeclarator],
    ) -> CType {
        type_builder::build_full_ctype(self, type_spec, derived)
    }
}

/// Implement TypeConvertContext so shared type_builder functions can call back
/// into the lowerer for type resolution and constant expression evaluation.
///
/// The 4 divergent methods handle lowering-specific behavior:
/// - typedef: also checks function pointer typedefs for richer type info
/// - struct/union: has caching, forward-declaration handling, enum bitfield fixup
/// - enum: returns CType::Int (enums are plain ints at IR level)
/// - typeof: evaluates the expression's actual type
impl type_builder::TypeConvertContext for Lowerer {
    fn typeof_object_space(&self, expr: &Expr) -> AddressSpace {
        self.get_addr_space_of_struct_expr(expr)
    }

    fn resolve_typedef(&self, name: &str) -> CType {
        // Check function pointer typedefs first (they carry richer type info)
        if let Some(fptr_ctype) = self.build_function_pointer_ctype_from_typedef(name) {
            return fptr_ctype;
        }
        // Direct CType lookup from typedef map
        if let Some(ctype) = self.types.typedefs.get(name) {
            return ctype.clone();
        }
        CType::Int // fallback for unresolved typedef
    }

    fn resolve_struct_or_union(
        &self,
        name: &Option<String>,
        _span: Span,
        fields: &Option<Vec<StructFieldDecl>>,
        is_union: bool,
        is_packed: bool,
        pragma_pack: Option<usize>,
        struct_aligned: Option<usize>,
        reverse_sso: bool,
    ) -> CType {
        self.struct_or_union_to_ctype(
            name,
            fields,
            is_union,
            is_packed,
            pragma_pack,
            struct_aligned,
            reverse_sso,
        )
    }

    fn resolve_enum(
        &self,
        name: &Option<String>,
        _span: Span,
        variants: &Option<Vec<EnumVariant>>,
        is_packed: bool,
    ) -> CType {
        // Body-less references reuse the definition visible in this scope.
        // Besides packed size, its values carry the signedness chosen for the
        // enum's compatible integer type (a negative value means `int`; an
        // all-nonnegative enum through UINT_MAX means `unsigned int`), and
        // its fixed type. The width rules are `EnumType`'s, as in sema.
        crate::common::type_builder::enum_type_of(
            name,
            variants,
            is_packed,
            name.as_ref().and_then(|n| self.types.enum_types.get(n)),
            None,
            |v| self.enum_variant_value(v),
        )
        .compatible_ctype()
    }

    fn resolve_typeof_expr(&self, expr: &Expr) -> CType {
        // For _Generic selections inside typeof(), resolve directly to avoid
        // stale cached None results from get_expr_ctype's memoization cache.
        // The cache can hold None when the same _Generic AST node was
        // first evaluated before local variable types were fully available
        // (e.g., during earlier type resolution passes). By calling
        // resolve_generic_selection_ctype directly we bypass the cache.
        if let Expr::GenericSelection(controlling, associations, _) = expr {
            if let Some(ctype) = self.resolve_generic_selection_ctype(controlling, associations) {
                return ctype;
            }
        }
        self.get_expr_ctype(expr).unwrap_or(CType::Int)
    }

    fn eval_array_bound_len(&self, expr: &Expr, elem: &CType) -> Option<usize> {
        self.expr_as_array_size(expr).and_then(|n| {
            if n < 0 {
                return None; // Negative array sizes are rejected by sema
            }
            // Same two rules as sema (which has already reported them): the
            // count must fit the target's `usize` (on `-m32` a conversion
            // truncation is a different array -- `char a[4294967296]` became a
            // zero-element one), and the byte size must not exceed the target's
            // PTRDIFF_MAX. Repeated here so that lowering, which can rebuild a
            // type from a template the sema pass never looked at (e.g. a
            // generic selection's arm), cannot produce a `CType::Array` whose
            // size is meaningless.
            if (n as u128) > usize::MAX as u128 {
                return None;
            }
            let n = n as usize;
            let elem_size = elem.size_ctx(&*self.types.borrow_struct_layouts());
            if (n as u128) * (elem_size as u128) > max_object_bytes() as u128 {
                return None;
            }
            Some(n)
        })
    }
}
