//! Type resolution, predicates, size/alignment computation, and declaration
//! layout for the lowerer.
//!
//! Builtin seeding lives in types_seed.rs; CType conversion and the
//! TypeConvertContext trait impl live in types_ctype.rs.

use super::lower::Lowerer;
use crate::common::types::{CType, IrType, RcLayout, StructField, StructLayout};
use crate::frontend::parser::ast::{DerivedDeclarator, Expr, StructFieldDecl, TypeSpecifier};
use std::rc::Rc;

impl Lowerer {
    /// Resolve a TypeSpecifier, following TypeofType wrappers.
    /// TypedefName resolution now goes through CType (see type_spec_to_ctype).
    /// This only resolves non-typedef wrappers like TypeofType.
    pub(super) fn resolve_type_spec<'a>(&'a self, ts: &'a TypeSpecifier) -> &'a TypeSpecifier {
        let mut current = ts;
        for _ in 0..32 {
            if let TypeSpecifier::TypeofType(inner, _) = current {
                current = inner;
                continue;
            }
            break;
        }
        current
    }

    /// Resolve a TypeSpecifier to its underlying CType for typedef/typeof,
    /// returning None for non-typedef/typeof specifiers.
    /// This is a lightweight lookup (no array size evaluation or function pointer building).
    fn resolve_typedef_ctype(&self, ts: &TypeSpecifier) -> Option<CType> {
        match ts {
            TypeSpecifier::TypedefName(name) => self.types.typedefs.get(name).cloned(),
            TypeSpecifier::TypeofType(inner, _) => self.resolve_typedef_ctype(inner),
            TypeSpecifier::Typeof(expr, _) => self.get_expr_ctype(expr),
            _ => None,
        }
    }

    /// Check if a TypeSpecifier resolves to a Bool type (through typedefs).
    pub(super) fn is_type_bool(&self, ts: &TypeSpecifier) -> bool {
        matches!(ts, TypeSpecifier::Bool)
            || self
                .resolve_typedef_ctype(ts)
                .is_some_and(|ct| matches!(ct, CType::Bool))
    }

    /// Check if a TypeSpecifier resolves to a struct or union type (through typedefs).
    pub(super) fn is_type_struct_or_union(&self, ts: &TypeSpecifier) -> bool {
        matches!(ts, TypeSpecifier::Struct(.., _) | TypeSpecifier::Union(..))
            || self
                .resolve_typedef_ctype(ts)
                .is_some_and(|ct| ct.is_struct_or_union())
    }

    /// Whether a parameter CType is a transparent union whose FIRST member is a
    /// scalar (integer or pointer). Such a parameter travels as that scalar
    /// (`transparent_union_arg` converts the argument), and only it is excluded
    /// from the by-value aggregate path. Keyed on the CType, not the
    /// TypeSpecifier, because an anonymous union has no tag for the
    /// TypeSpecifier lookup to find; its layout key is the only handle.
    ///
    /// Any other transparent union (first member a struct, union, array or
    /// vector) is a by-value aggregate, classified by its first member
    /// (`classify_record`): the psABI passes it exactly as that member.
    pub(super) fn ctype_is_scalar_transparent_union(&self, ct: &CType) -> bool {
        match ct {
            CType::Union(key) => self
                .types
                .borrow_struct_layouts()
                .get(&**key)
                .is_some_and(|l| {
                    l.is_transparent_union
                        && l.fields
                            .first()
                            .is_some_and(|f| f.ty.is_integer() || f.ty.is_pointer_like())
                }),
            _ => false,
        }
    }

    /// Check if a TypeSpecifier resolves to a complex type (through typedefs).
    pub(super) fn is_type_complex(&self, ts: &TypeSpecifier) -> bool {
        matches!(
            ts,
            TypeSpecifier::ComplexFloat
                | TypeSpecifier::ComplexDouble
                | TypeSpecifier::ComplexLongDouble
        ) || self
            .resolve_typedef_ctype(ts)
            .is_some_and(|ct| ct.is_complex())
    }

    /// Check if a TypeSpecifier resolves to a pointer type (through typedefs).
    pub(super) fn is_type_pointer(&self, ts: &TypeSpecifier) -> bool {
        matches!(ts, TypeSpecifier::Pointer(_, _))
            || self
                .resolve_typedef_ctype(ts)
                .is_some_and(|ct| matches!(ct, CType::Pointer(_, _)))
    }

    /// Resolve typeof(expr) to a concrete TypeSpecifier by analyzing the expression type.
    /// Returns a new TypeSpecifier if the input is Typeof, otherwise returns a clone of the input.
    /// Note: TypedefName resolution now goes through CType, so typeof on a typedef
    /// is handled by resolving the typedef to CType first.
    pub(super) fn resolve_typeof(&self, ts: &TypeSpecifier) -> TypeSpecifier {
        match ts {
            TypeSpecifier::Typeof(expr, _) => {
                // For _Generic selections inside typeof(), resolve fresh to avoid stale cache.
                let ctype =
                    if let Expr::GenericSelection(controlling, associations, _) = expr.as_ref() {
                        self.resolve_generic_selection_ctype(controlling, associations)
                    } else {
                        self.get_expr_ctype(expr)
                    };
                if let Some(ctype) = ctype {
                    Self::ctype_to_type_spec(&ctype)
                } else {
                    self.emit_warning(
                        "could not resolve type of 'typeof' expression; defaulting to 'int'",
                        expr.span(),
                    );
                    TypeSpecifier::Int // fallback
                }
            }
            TypeSpecifier::TypeofType(inner, _) => self.resolve_typeof(inner),
            TypeSpecifier::TypedefName(name) => {
                // Typedefs now store CType. Convert back to TypeSpecifier for
                // code that still needs a TypeSpecifier (e.g., typeof resolution).
                if let Some(ctype) = self.types.typedefs.get(name) {
                    Self::ctype_to_type_spec(ctype)
                } else {
                    ts.clone()
                }
            }
            other => other.clone(),
        }
    }

    /// Evaluate __builtin_types_compatible_p(type1, type2).
    /// Returns 1 if the unqualified types are compatible (same type after resolving
    /// typedefs and typeof), 0 otherwise. Follows GCC semantics: ignores top-level
    /// qualifiers, resolves typedefs, but considers signed/unsigned as distinct.
    pub(super) fn eval_types_compatible(
        &self,
        type1: &TypeSpecifier,
        type2: &TypeSpecifier,
        qualifiers1: &[u8],
        qualifiers2: &[u8],
    ) -> i32 {
        let ctype1 = self.type_spec_to_ctype(type1);
        let ctype2 = self.type_spec_to_ctype(type2);
        // Top-level CVR qualifiers do not affect compatibility; nested ones
        // (notably `char *` vs `const char *`) do. Derive the level count from
        // the resolved CType so a typedef'd array/pointer gets its implicit
        // outer levels even though they were absent from the query's tokens.
        fn qualifier_levels(ty: &CType) -> usize {
            match ty {
                CType::Pointer(inner, _) | CType::Array(inner, _) => 1 + qualifier_levels(inner),
                _ => 1,
            }
        }
        if crate::frontend::parser::ast::nested_type_qualifiers_compatible(
            qualifiers1,
            qualifier_levels(&ctype1),
            qualifiers2,
            qualifier_levels(&ctype2),
        ) && Self::ctypes_compatible(&ctype1, &ctype2)
        {
            1
        } else {
            0
        }
    }

    /// Check if two CTypes are compatible for `__builtin_types_compatible_p`.
    ///
    /// ONE definition, shared with sema: `crate::common::types::ctypes_compatible`.
    /// The private twin that used to live here compared function types with
    /// `CType::Function`'s derived equality, which includes the parameter
    /// NAMES, so an initializer folded in the lowering answered 0 for
    /// compatible function types that sema had already accepted as 1.
    fn ctypes_compatible(a: &CType, b: &CType) -> bool {
        crate::common::types::ctypes_compatible(a, b)
    }

    pub(super) fn type_spec_to_ir(&self, ts: &TypeSpecifier) -> IrType {
        use crate::common::types::target_is_32bit;
        let is_32bit = target_is_32bit();
        match ts {
            TypeSpecifier::Void => IrType::Void,
            TypeSpecifier::NullPtrT => IrType::Ptr,
            TypeSpecifier::Bool => IrType::U8,
            // NOTE: plain char vs signed char is resolved at PARSE time (the
            // parser emits UnsignedChar for plain char on unsigned-char
            // targets), so TypeSpecifier::Char here always means explicit
            // `signed char` and lowers to I8 unconditionally.
            TypeSpecifier::Char | TypeSpecifier::SignedChar => IrType::I8,
            TypeSpecifier::UnsignedChar | TypeSpecifier::PlainUnsignedChar => IrType::U8,
            TypeSpecifier::Short => IrType::I16,
            TypeSpecifier::UnsignedShort => IrType::U16,
            TypeSpecifier::Int | TypeSpecifier::Signed => IrType::I32,
            TypeSpecifier::UnsignedInt | TypeSpecifier::Unsigned => IrType::U32,
            TypeSpecifier::Long => {
                if is_32bit {
                    IrType::I32
                } else {
                    IrType::I64
                }
            }
            TypeSpecifier::UnsignedLong => {
                if is_32bit {
                    IrType::U32
                } else {
                    IrType::U64
                }
            }
            TypeSpecifier::LongLong => IrType::I64,
            TypeSpecifier::UnsignedLongLong => IrType::U64,
            TypeSpecifier::Int128 => IrType::I128,
            TypeSpecifier::UnsignedInt128 => IrType::U128,
            TypeSpecifier::Float => IrType::F32,
            TypeSpecifier::Double => IrType::F64,
            TypeSpecifier::LongDouble => IrType::F128,
            TypeSpecifier::Float128 => IrType::U128,
            TypeSpecifier::Float16 | TypeSpecifier::BFloat16 => IrType::U16,
            TypeSpecifier::Decimal32 => IrType::D32,
            TypeSpecifier::Decimal64 => IrType::D64,
            TypeSpecifier::Decimal128 => IrType::U128,
            TypeSpecifier::ComplexFloat
            | TypeSpecifier::ComplexDouble
            | TypeSpecifier::ComplexLongDouble => IrType::Ptr,
            TypeSpecifier::Pointer(_, _) => IrType::Ptr,
            TypeSpecifier::Array(_, _) => IrType::Ptr,
            TypeSpecifier::Struct(.., _) | TypeSpecifier::Union(.., _) => IrType::Ptr,
            // Size and signedness come from the enum's compatible type: its
            // values (`1U << 31` is unsigned 32-bit), packing, or C23 fixed
            // underlying type.
            TypeSpecifier::Enum(.., _) => IrType::from_ctype(&self.type_spec_to_ctype(ts)),
            TypeSpecifier::TypedefName(name) => {
                // Resolve typedef through CType
                if let Some(ctype) = self.types.typedefs.get(name) {
                    IrType::from_ctype(ctype)
                } else if is_32bit {
                    IrType::I32
                } else {
                    IrType::I64
                }
            }
            TypeSpecifier::Typeof(expr, _) => {
                // For _Generic selections inside typeof(), resolve fresh to avoid stale cache.
                let ctype =
                    if let Expr::GenericSelection(controlling, associations, _) = expr.as_ref() {
                        self.resolve_generic_selection_ctype(controlling, associations)
                    } else {
                        self.get_expr_ctype(expr)
                    };
                if let Some(ctype) = ctype {
                    IrType::from_ctype(&ctype)
                } else if is_32bit {
                    IrType::I32
                } else {
                    IrType::I64
                }
            }
            TypeSpecifier::TypeofType(inner, _) => self.type_spec_to_ir(inner),
            TypeSpecifier::FunctionPointer(..) => IrType::Ptr, // function pointer is a pointer
            TypeSpecifier::BareFunction(..) => IrType::Ptr, // bare function type decays to pointer
            // AutoType should be resolved before reaching here (in lower_local_decl)
            TypeSpecifier::AutoType => {
                if is_32bit {
                    IrType::I32
                } else {
                    IrType::I64
                }
            }
            // Vector type: return the element IR type (used for per-element operations)
            TypeSpecifier::Vector(inner, _) | TypeSpecifier::ExtVector(inner, _) => {
                self.type_spec_to_ir(inner)
            }
        }
    }

    /// Get the (size, alignment) for a scalar type specifier. Returns None for
    /// compound types (arrays, structs, unions) that need recursive computation.
    fn scalar_type_size_align(ts: &TypeSpecifier) -> Option<(usize, usize)> {
        use crate::common::types::target_ptr_size;
        let ptr_sz = target_ptr_size();
        // On i686 (ILP32): long=4, pointer=4, double aligned to 4, long double=12 aligned to 4
        match ts {
            TypeSpecifier::Void | TypeSpecifier::Bool => Some((1, 1)),
            TypeSpecifier::Char
            | TypeSpecifier::SignedChar
            | TypeSpecifier::UnsignedChar
            | TypeSpecifier::PlainUnsignedChar => Some((1, 1)),
            TypeSpecifier::Short | TypeSpecifier::UnsignedShort => Some((2, 2)),
            TypeSpecifier::Int
            | TypeSpecifier::UnsignedInt
            | TypeSpecifier::Signed
            | TypeSpecifier::Unsigned => Some((4, 4)),
            TypeSpecifier::Long | TypeSpecifier::UnsignedLong => Some((ptr_sz, ptr_sz)),
            TypeSpecifier::LongLong | TypeSpecifier::UnsignedLongLong => {
                // On i686, long long is 8 bytes but aligned to 4
                let align = if ptr_sz == 4 { 4 } else { 8 };
                Some((8, align))
            }
            TypeSpecifier::Int128 | TypeSpecifier::UnsignedInt128 => Some((16, 16)),
            TypeSpecifier::Float => Some((4, 4)),
            TypeSpecifier::Double => {
                let align = if ptr_sz == 4 { 4 } else { 8 };
                Some((8, align))
            }
            TypeSpecifier::LongDouble => {
                if ptr_sz == 4 {
                    Some((12, 4))
                } else {
                    Some((16, 16))
                }
            }
            // _Float128 (IEEE binary128): 16 bytes, 16-byte aligned (LP64).
            TypeSpecifier::Float128 => Some((16, 16)),
            TypeSpecifier::Float16 | TypeSpecifier::BFloat16 => Some((2, 2)),
            // C23 decimals (BID): sizeof = 4/8/16 on both x86-64 and i386;
            // GCC aligns _Decimal64 to 8 and _Decimal128 to 16 even on
            // i386 (unlike the long-long align-4 rule), _Decimal32 to 4.
            TypeSpecifier::Decimal32 => Some((4, 4)),
            TypeSpecifier::Decimal64 => Some((8, 8)),
            TypeSpecifier::Decimal128 => Some((16, 16)),
            TypeSpecifier::ComplexFloat => Some((8, 4)),
            TypeSpecifier::ComplexDouble => {
                let align = if ptr_sz == 4 { 4 } else { 8 };
                Some((16, align))
            }
            TypeSpecifier::ComplexLongDouble => {
                if ptr_sz == 4 {
                    Some((24, 4))
                } else {
                    Some((32, 16))
                }
            }
            TypeSpecifier::Pointer(_, _) | TypeSpecifier::NullPtrT => Some((ptr_sz, ptr_sz)),
            // Enums resolve through their CType (callers' enum branch).
            TypeSpecifier::TypedefName(_) => Some((ptr_sz, ptr_sz)), // fallback for unresolved typedefs
            _ => None,
        }
    }

    /// Look up a struct/union layout by tag name, returning a cheap Rc clone.
    fn get_struct_union_layout_by_tag(&self, kind: &str, tag: &str) -> Option<RcLayout> {
        let key = format!("{}.{}", kind, tag);
        self.types.borrow_struct_layouts().get(&key).cloned()
    }

    /// Get the struct/union layout for a resolved TypeSpecifier.
    /// Handles both inline field definitions and tag-only forward references.
    /// Returns an Rc<StructLayout> for cheap cloning.
    fn struct_union_layout(&self, ts: &TypeSpecifier) -> Option<RcLayout> {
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
                // Use cached layout for tagged or previously lowered anonymous structs
                if let Some(tag) = tag {
                    if let Some(layout) = self
                        .types
                        .borrow_struct_layouts()
                        .get(&format!("struct.{}", tag))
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
            TypeSpecifier::Union(
                tag,
                Some(fields),
                is_packed,
                pragma_pack,
                struct_aligned,
                reverse_sso,
                _,
            ) => {
                // Use cached layout for tagged or previously lowered anonymous unions
                if let Some(tag) = tag {
                    if let Some(layout) = self
                        .types
                        .borrow_struct_layouts()
                        .get(&format!("union.{}", tag))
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
            TypeSpecifier::Struct(Some(tag), None, .., _) => {
                self.get_struct_union_layout_by_tag("struct", tag)
            }
            TypeSpecifier::Union(Some(tag), None, .., _) => {
                self.get_struct_union_layout_by_tag("union", tag)
            }
            _ => None,
        }
    }

    pub(super) fn compute_struct_union_layout_packed(
        &self,
        fields: &[StructFieldDecl],
        is_union: bool,
        max_field_align: Option<usize>,
        pragma_pack: Option<usize>,
        reverse_sso: bool,
    ) -> StructLayout {
        let struct_fields: Vec<StructField> = fields
            .iter()
            .filter_map(|f| {
                let bit_width = f
                    .bit_width
                    .as_ref()
                    .and_then(|bw| self.eval_const_expr(bw).and_then(|c| c.to_u32()));
                // An enum bit-field has the enum's compatible integer type
                // (`unsigned int` unless an enumerator is negative), which
                // `struct_field_ctype` already resolves.
                let ty = self.struct_field_ctype(f);
                // Member-level requests (`aligned(N)`, `_Alignas`) only raise;
                // a typedef-level `aligned` REPLACES the type's alignment (it
                // may lower it) — see `StructField::type_align`.
                // `alignof_type` already includes an aligned typedef's override.
                let field_alignment = crate::common::types::strictest_alignment([
                    f.alignment,
                    f.alignas_type.as_ref().map(|ts| self.alignof_type(ts)),
                ]);
                let type_align = self.typedef_alignment_for_type_spec(&f.type_spec).copied();
                // C11 6.7.2.1p13: unnamed members must be struct/union. An unnamed
                // non-aggregate (no name, no bit-width) is a constraint violation GCC
                // ignores entirely; drop it from layout + initializers.
                if f.name.is_none()
                    && bit_width.is_none()
                    && !matches!(ty, CType::Struct(_) | CType::Union(_))
                {
                    return None;
                }
                Some(StructField {
                    use_attrs: f.use_attrs.clone(),
                    declaration_span: f.span,
                    own_cvr: None,
                    written_typedef: crate::common::qualifiers::written_typedef(&f.type_spec),
                    name: f.name.clone().unwrap_or_default(),
                    ty,
                    bit_width,
                    alignment: field_alignment,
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
        if is_union {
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
        }
    }

    pub(super) fn sizeof_type(&self, ts: &TypeSpecifier) -> usize {
        // Handle TypedefName through CType
        if let TypeSpecifier::TypedefName(name) = ts {
            if let Some(ctype) = self.types.typedefs.get(name) {
                return ctype.size_ctx(&*self.types.borrow_struct_layouts());
            }
            return crate::common::types::target_ptr_size(); // fallback
        }
        // An enum's size depends on its values (1/2 bytes packed; 4 or 8
        // otherwise), so it resolves through its CType like every other use.
        if matches!(ts, TypeSpecifier::Enum(..)) {
            let ctype = self.type_spec_to_ctype(ts);
            return ctype.size_ctx(&*self.types.borrow_struct_layouts());
        }
        // Handle typeof(expr) by resolving the expression's type
        if let TypeSpecifier::Typeof(expr, _) = ts {
            if let Some(ctype) = self.get_expr_ctype(expr) {
                return ctype.size_ctx(&*self.types.borrow_struct_layouts());
            }
            return crate::common::types::target_ptr_size(); // fallback
        }
        // Handle typeof(type-name) by recursing on the inner type specifier
        if let TypeSpecifier::TypeofType(inner, _) = ts {
            return self.sizeof_type(inner);
        }
        // vector_size carries its explicit byte width; ext_vector_type uses
        // the padded CType layout and explicit logical lane count.
        if let TypeSpecifier::Vector(_, total_bytes) = ts {
            return *total_bytes;
        }
        if matches!(ts, TypeSpecifier::ExtVector(..)) {
            let ctype = self.type_spec_to_ctype(ts);
            return ctype.size_ctx(&*self.types.borrow_struct_layouts());
        }
        let ts = self.resolve_type_spec(ts);
        if let Some((size, _)) = Self::scalar_type_size_align(ts) {
            return size;
        }
        if let TypeSpecifier::Array(elem, Some(size_expr)) = ts {
            let elem_size = self.sizeof_type(elem);
            return self
                .array_bound_elems(size_expr, elem_size)
                .map(|n| elem_size.saturating_mul(n))
                .unwrap_or(elem_size);
        }
        self.struct_union_layout(ts)
            .map(|l| l.size)
            .unwrap_or(crate::common::types::target_ptr_size())
    }

    /// Compute the alignment of a type in bytes (_Alignof).
    pub(super) fn alignof_type(&self, ts: &TypeSpecifier) -> usize {
        // Handle TypedefName through CType, incorporating typedef alignment overrides
        if let TypeSpecifier::TypedefName(name) = ts {
            let natural = if let Some(ctype) = self.types.typedefs.get(name) {
                self.ctype_align(ctype)
            } else {
                crate::common::types::target_ptr_size() // fallback
            };
            // A typedef-level `aligned(N)` REPLACES the alignment — it can
            // both raise and lower it (GCC documentation; measured on GCC
            // 16.2: `typedef double D4 aligned(4)` → `_Alignof(D4)` 4,
            // `typedef v64 A8 aligned(8)` → 8).
            if let Some(&td_align) = self.types.typedef_alignments.get(name) {
                return td_align;
            }
            return natural;
        }
        // Handle typeof(expr) by resolving the expression's type
        if let TypeSpecifier::Typeof(expr, _) = ts {
            if let Some(ctype) = self.get_expr_ctype(expr) {
                return self.ctype_align(&ctype);
            }
            return crate::common::types::target_ptr_size(); // fallback
        }
        // Handle typeof(type-name) by recursing on the inner type specifier
        if let TypeSpecifier::TypeofType(inner, _) = ts {
            return self.alignof_type(inner);
        }
        // Vectors: GCC TYPE_ALIGN (full size on x86 — drives struct layout,
        // parameter passing and object alignment; see
        // `common::types::vector_type_align`); ext_vector_type uses the
        // target-specific padded layout computed by CType. The C11 _Alignof
        // cap is applied by `c11_alignof_type`, never here.
        if matches!(
            ts,
            TypeSpecifier::Vector(..) | TypeSpecifier::ExtVector(..) | TypeSpecifier::Enum(..)
        ) {
            return self.ctype_align(&self.type_spec_to_ctype(ts));
        }
        let ts = self.resolve_type_spec(ts);
        if let Some((_, align)) = Self::scalar_type_size_align(ts) {
            return align;
        }
        if let TypeSpecifier::Array(elem, _) = ts {
            return self.alignof_type(elem);
        }
        self.struct_union_layout(ts)
            .map(|l| l.align)
            .unwrap_or(crate::common::types::target_ptr_size())
    }

    /// C11 `_Alignof(type-name)`: GCC's `min_align_of_type` — `alignof_type`
    /// capped at `BIGGEST_ALIGNMENT` unless the type is user-aligned (see
    /// `CType::c11_alignof_ctx`). A typedef carrying its own `aligned`
    /// override is user-aligned by definition.
    pub(super) fn c11_alignof_type(&self, ts: &TypeSpecifier) -> usize {
        let align = self.alignof_type(ts);
        if align <= crate::common::types::target_biggest_alignment() {
            return align;
        }
        if let TypeSpecifier::TypedefName(name) = ts {
            if self.types.typedef_alignments.contains_key(name) {
                return align;
            }
        }
        let ctype = self.type_spec_to_ctype(ts);
        let capped = ctype.c11_alignof_ctx(&*self.types.borrow_struct_layouts());
        // `alignof_type` may know more than the CType (typeof, typedef
        // chains); the cap can only lower the answer.
        align.min(capped)
    }

    /// Compute preferred (natural) alignment of a type in bytes (__alignof__).
    /// On i686: __alignof__(long long) == 8, __alignof__(double) == 8.
    pub(super) fn preferred_alignof_type(&self, ts: &TypeSpecifier) -> usize {
        use crate::common::types::target_ptr_size;
        let ptr_sz = target_ptr_size();
        if ptr_sz != 4 {
            return self.alignof_type(ts);
        }
        // Handle TypedefName through CType preferred alignment
        if let TypeSpecifier::TypedefName(name) = ts {
            let natural = if let Some(ctype) = self.types.typedefs.get(name) {
                ctype.preferred_align_ctx(&*self.types.borrow_struct_layouts())
            } else {
                target_ptr_size()
            };
            // Typedef `aligned(N)` replaces the alignment (see `alignof_type`).
            if let Some(&td_align) = self.types.typedef_alignments.get(name) {
                return td_align;
            }
            return natural;
        }
        if let TypeSpecifier::Typeof(expr, _) = ts {
            if let Some(ctype) = self.get_expr_ctype(expr) {
                return ctype.preferred_align_ctx(&*self.types.borrow_struct_layouts());
            }
            return target_ptr_size();
        }
        if let TypeSpecifier::TypeofType(inner, _) = ts {
            return self.preferred_alignof_type(inner);
        }
        if matches!(
            ts,
            TypeSpecifier::Vector(..) | TypeSpecifier::ExtVector(..) | TypeSpecifier::Enum(..)
        ) {
            return self
                .type_spec_to_ctype(ts)
                .preferred_align_ctx(&*self.types.borrow_struct_layouts());
        }
        let ts = self.resolve_type_spec(ts);
        // On i686, check if scalar type has preferred alignment different from ABI
        match ts {
            TypeSpecifier::LongLong | TypeSpecifier::UnsignedLongLong | TypeSpecifier::Double => {
                return 8;
            }
            TypeSpecifier::ComplexDouble => return 8,
            _ => {}
        }
        // Fall back to normal alignof for all other types
        if let Some((_, align)) = Self::scalar_type_size_align(ts) {
            return align;
        }
        if let TypeSpecifier::Array(elem, _) = ts {
            return self.preferred_alignof_type(elem);
        }
        self.struct_union_layout(ts)
            .map(|l| l.align)
            .unwrap_or(target_ptr_size())
    }

    /// Return the typedef alignment override for a type specifier, if any.
    /// For `TypeSpecifier::TypedefName("foo")`, looks up `foo` in `typedef_alignments`.
    pub(super) fn typedef_alignment_for_type_spec(&self, ts: &TypeSpecifier) -> Option<&usize> {
        if let TypeSpecifier::TypedefName(name) = ts {
            self.types.typedef_alignments.get(name)
        } else {
            None
        }
    }

    /// Collect array dimensions from derived declarators.
    /// Returns None for unsized dimensions (e.g., `int arr[]`).
    fn collect_derived_array_dims(&self, derived: &[DerivedDeclarator]) -> Vec<Option<usize>> {
        derived
            .iter()
            .filter_map(|d| {
                if let DerivedDeclarator::Array(size_expr) = d {
                    Some(
                        size_expr
                            .as_ref()
                            .and_then(|e| self.array_bound_elems(e, 0)),
                    )
                } else {
                    None
                }
            })
            .collect()
    }

    /// Compute strides from an array of dimension sizes and a base element size.
    /// stride[i] = product(dims[i+1..]) * base_elem_size.
    /// E.g., dims=[3,4], base=4 -> strides=[16, 4].
    fn compute_strides_from_dims(dims: &[usize], base_elem_size: usize) -> Vec<usize> {
        let mut strides = Vec::with_capacity(dims.len());
        for i in 0..dims.len() {
            let stride: usize = dims[i + 1..].iter().product::<usize>().max(1) * base_elem_size;
            strides.push(stride);
        }
        strides
    }

    /// For a pointer-to-array parameter type (e.g., Pointer(Array(Array(Int, 4), 3))),
    /// compute the array dimension strides for multi-dimensional subscript access.
    /// Returns strides for depth 0, 1, 2, ... where depth 0 is the outermost subscript.
    /// E.g., for int (*arr)[3][4]: strides = [3*4*4=48, 4*4=16, 4]
    /// For int (*arr)[3]: strides = [3*4=12, 4]
    pub(super) fn compute_ptr_array_strides(&self, type_spec: &TypeSpecifier) -> Vec<usize> {
        let ts = self.resolve_type_spec(type_spec);
        if let TypeSpecifier::Pointer(inner, _) = ts {
            // Collect dimensions from nested Array types
            let mut dims: Vec<usize> = Vec::new();
            let mut current = inner;
            loop {
                let resolved = self.resolve_type_spec(current);
                if let TypeSpecifier::Array(elem, size_expr) = resolved {
                    let n = size_expr
                        .as_ref()
                        .and_then(|e| self.array_bound_elems(e, 0))
                        .unwrap_or(1);
                    dims.push(n);
                    current = elem;
                } else {
                    break;
                }
            }
            if dims.is_empty() {
                return vec![];
            }
            // Compute base element size (the innermost non-array type)
            let base_elem_size = self.sizeof_type(current);
            // Strides: [full_size, stride_for_dim_1, ..., base_elem_size]
            // full_size = product(all_dims) * base, then per-dim strides
            let full_size: usize = dims.iter().product::<usize>() * base_elem_size;
            let mut strides = vec![full_size];
            strides.extend(Self::compute_strides_from_dims(&dims, base_elem_size));
            strides
        } else {
            // Fall back to CType for typedef'd pointer-to-array types
            let ctype = self.type_spec_to_ctype(type_spec);
            if let CType::Pointer(ref inner_ct, _) = ctype {
                let mut dims: Vec<usize> = Vec::new();
                let mut current_ct = inner_ct.as_ref();
                while let CType::Array(elem_ct, size) = current_ct {
                    dims.push(size.unwrap_or(1));
                    current_ct = elem_ct.as_ref();
                }
                if dims.is_empty() {
                    return vec![];
                }
                let base_elem_size = current_ct
                    .size_ctx(&*self.types.borrow_struct_layouts())
                    .max(1);
                let full_size: usize = dims.iter().product::<usize>() * base_elem_size;
                let mut strides = vec![full_size];
                strides.extend(Self::compute_strides_from_dims(&dims, base_elem_size));
                strides
            } else {
                vec![]
            }
        }
    }

    /// Compute allocation info for a declaration.
    /// Returns (alloc_size, elem_size, is_array, is_pointer, array_dim_strides).
    /// For multi-dimensional arrays like int a[2][3], array_dim_strides = [12, 4]
    /// (stride for dim 0 = 3*4=12, stride for dim 1 = 4).
    pub(super) fn compute_decl_info(
        &self,
        ts: &TypeSpecifier,
        derived: &[DerivedDeclarator],
    ) -> (usize, usize, bool, bool, Vec<usize>) {
        use crate::common::types::target_ptr_size;
        let ptr_sz = target_ptr_size();
        let ts = self.resolve_type_spec(ts);
        // Resolve the type spec through CType for typedef detection
        let resolved_ctype = self.type_spec_to_ctype(ts);
        // Check for pointer declarators (from derived or from the resolved type itself)
        let has_pointer = derived
            .iter()
            .any(|d| matches!(d, DerivedDeclarator::Pointer(..)))
            || matches!(ts, TypeSpecifier::Pointer(_, _))
            || matches!(resolved_ctype, CType::Pointer(_, _));

        let has_array = derived
            .iter()
            .any(|d| matches!(d, DerivedDeclarator::Array(_)))
            || matches!(resolved_ctype, CType::Array(_, _));

        // Handle pointer and array combinations
        if has_pointer && !has_array {
            // Simple pointer: int *p, or typedef'd pointer (e.g., typedef struct Foo *FooPtr)
            let ptr_count = derived
                .iter()
                .filter(|d| matches!(d, DerivedDeclarator::Pointer(..)))
                .count();
            let elem_size = if let TypeSpecifier::Pointer(inner, _) = ts {
                if ptr_count >= 1 {
                    ptr_sz
                } else {
                    self.sizeof_type(inner)
                }
            } else if let CType::Pointer(ref inner_ct, _) = resolved_ctype {
                // Pointer from typedef resolution
                if ptr_count >= 1 {
                    ptr_sz
                } else {
                    inner_ct.size_ctx(&*self.types.borrow_struct_layouts())
                }
            } else if ptr_count >= 2 {
                ptr_sz
            } else {
                self.sizeof_type(ts)
            };
            return (ptr_sz, elem_size, false, true, vec![]);
        }
        if has_pointer && has_array {
            // Determine whether this is "array of pointers" or "pointer to array"
            // by looking at the LAST element of the derived list (outermost type wrapper).
            // The last element determines what the overall declaration IS:
            // - Last is Array: it's an array (of pointers to something)
            //   e.g., int *arr[3] -> derived=[Pointer, Array(3)] -> array of ptrs
            //   e.g., int (*ptrs[3])[4] -> derived=[Array(4), Pointer, Array(3)] -> array of ptrs-to-arrays
            // - Last is Pointer: it's a pointer (to an array)
            //   e.g., int (*p)[5] -> derived=[Array(5), Pointer] -> pointer to array
            let has_func_ptr = derived.iter().any(|d| {
                matches!(
                    d,
                    DerivedDeclarator::FunctionPointer(..) | DerivedDeclarator::Function(..)
                )
            });

            // If pointer is from resolved type spec (not in derived), and array is in derived,
            // this is an array of typedef'd pointers
            let ptr_pos = derived
                .iter()
                .position(|d| matches!(d, DerivedDeclarator::Pointer(..)));
            let pointer_from_type_spec = ptr_pos.is_none()
                && (matches!(ts, TypeSpecifier::Pointer(_, _))
                    || matches!(resolved_ctype, CType::Pointer(_, _)));

            // Check if the outermost (last) derived element is an Array
            let last_is_array = matches!(derived.last(), Some(DerivedDeclarator::Array(_)));

            if has_func_ptr || pointer_from_type_spec || last_is_array {
                // Array of pointers (or array of pointers-to-arrays, etc.)
                // Each element is a pointer (8 bytes).
                // Collect the variable's own array dimensions:
                // - For regular pointer arrays like int *arr[3] (derived=[Pointer, Array(3)]):
                //   Array dims AFTER the last Pointer are the variable's dimensions.
                // - For function pointer arrays like int (*ops[3])(int,int)
                //   (derived=[Array(3), Pointer, FunctionPointer(...)]):
                //   Array dims BEFORE the Pointer are the variable's dimensions,
                //   because the Pointer+FunctionPointer group describes the element type.
                let last_ptr_pos = derived
                    .iter()
                    .rposition(|d| matches!(d, DerivedDeclarator::Pointer(..)));
                let array_dims: Vec<Option<usize>> = if let Some(lpp) = last_ptr_pos {
                    // First try: collect Array dims after the last pointer
                    let after_dims: Vec<Option<usize>> = derived[lpp + 1..]
                        .iter()
                        .filter_map(|d| {
                            if let DerivedDeclarator::Array(size_expr) = d {
                                Some(
                                    size_expr
                                        .as_ref()
                                        .and_then(|e| self.array_bound_elems(e, 0)),
                                )
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !after_dims.is_empty() {
                        after_dims
                    } else if has_func_ptr {
                        // For legacy `[Array(3), Pointer, FuncPtr]` encodings, outer
                        // array dims sit immediately before the syntax-marker `Pointer`
                        // with NO return-type `Pointer` after them. In contrast, for
                        // `int (*(*fp)(int))[4]` (`[Array(4), Pointer(ret), Pointer(syntax), FuncPtr]`),
                        // `Array(4)` precedes `Pointer(ret)` and belongs to the return
                        // type, not the variable's own array dimensions.
                        let prefix = &derived[..lpp];
                        let outer_start = prefix
                            .iter()
                            .rposition(|d| matches!(d, DerivedDeclarator::Pointer(..)))
                            .map_or(0, |p| p + 1);
                        prefix[outer_start..]
                            .iter()
                            .filter_map(|d| {
                                if let DerivedDeclarator::Array(size_expr) = d {
                                    Some(
                                        size_expr
                                            .as_ref()
                                            .and_then(|e| self.array_bound_elems(e, 0)),
                                    )
                                } else {
                                    None
                                }
                            })
                            .collect()
                    } else {
                        after_dims
                    }
                } else {
                    // Pointer comes from type spec (typedef'd pointer/func ptr),
                    // not from derived list. All array dims in derived belong to
                    // the variable's own dimensions.
                    self.collect_derived_array_dims(derived)
                };
                if array_dims.is_empty() {
                    return (ptr_sz, ptr_sz, false, true, vec![]);
                }
                let resolved_dims: Vec<usize> =
                    array_dims.iter().map(|d| d.unwrap_or(256)).collect();
                let total_size: usize = resolved_dims.iter().product::<usize>() * ptr_sz;
                let strides = if resolved_dims.len() > 1 {
                    Self::compute_strides_from_dims(&resolved_dims, ptr_sz)
                } else {
                    vec![ptr_sz] // 1D pointer array: stride is just pointer size
                };
                return (total_size, ptr_sz, true, false, strides);
            }
            // Pointer to array (e.g., int (*p)[5]) - treat as pointer
            // The trailing Pointer entries in derived represent the outermost indirection
            // (e.g., `(*p)` adds one trailing Pointer). Everything before the trailing
            // Pointer(s) describes the pointed-to type.
            //
            // Examples:
            //   int (*p)[5]       -> derived=[Array(5), Pointer]          -> trailing=1, rest=[Array(5)]
            //   Node* (*p)[2]     -> derived=[Pointer, Array(2), Pointer] -> trailing=1, rest=[Pointer, Array(2)]
            //   char (**pp)[2]    -> derived=[Array(2), Pointer, Pointer] -> trailing=2, pp is ptr-to-ptr
            let trailing_ptr_count = derived
                .iter()
                .rev()
                .take_while(|d| matches!(d, DerivedDeclarator::Pointer(..)))
                .count();

            // When there are multiple trailing pointers (e.g., char (**pp)[2]),
            // the outermost pointer is a pointer-to-pointer, not pointer-to-array.
            // pp[i] strides by sizeof(pointer)=8 and requires a load (pointer deref).
            if trailing_ptr_count >= 2 {
                return (ptr_sz, ptr_sz, false, true, vec![]);
            }

            // The non-trailing portion of derived describes the pointed-to type.
            // Collect array dimensions and count any pointer entries (which make the
            // element type a pointer, e.g., Node* (*p)[2] has element type Node*).
            let rest = &derived[..derived.len() - trailing_ptr_count];
            let array_dims: Vec<usize> = rest
                .iter()
                .filter_map(|d| {
                    if let DerivedDeclarator::Array(size_expr) = d {
                        Some(
                            size_expr
                                .as_ref()
                                .and_then(|e| self.array_bound_elems(e, 0))
                                .unwrap_or(1),
                        )
                    } else {
                        None
                    }
                })
                .collect();
            // If the non-trailing part has Pointer entries, the element type includes
            // those pointer levels. E.g., for Node* (*p)[2], rest=[Pointer, Array(2)],
            // the Pointer makes the element type Node* (a pointer), so elem size = ptr_sz.
            let rest_has_pointer = rest
                .iter()
                .any(|d| matches!(d, DerivedDeclarator::Pointer(..)));
            let base_elem_size = if rest_has_pointer {
                ptr_sz
            } else {
                self.sizeof_type(ts)
            };
            let full_array_size: usize = if array_dims.is_empty() {
                base_elem_size
            } else {
                array_dims.iter().product::<usize>() * base_elem_size
            };

            // strides[0] = full pointed-to array size, then per-dim strides
            let mut strides = vec![full_array_size];
            if !array_dims.is_empty() {
                strides.extend(Self::compute_strides_from_dims(&array_dims, base_elem_size));
            }
            let elem_size = full_array_size;
            return (ptr_sz, elem_size, false, true, strides);
        }

        // If the resolved type itself is an Array (e.g., va_list = Array(Char, 24),
        // or typedef'd multi-dimensional arrays like typedef int arr_t[2][3])
        // and there are no derived array declarators, handle it as an array type.
        let derived_has_array = derived
            .iter()
            .any(|d| matches!(d, DerivedDeclarator::Array(_)));
        if !derived_has_array && !has_pointer {
            // Check both TypeSpecifier::Array and CType::Array (for typedef'd arrays)
            let is_ts_array = matches!(ts, TypeSpecifier::Array(_, _));
            let is_ctype_array = matches!(resolved_ctype, CType::Array(_, _));
            if is_ts_array {
                let all_dims = self.collect_type_array_dims(ts);
                let mut inner = ts;
                while let TypeSpecifier::Array(elem, _) = inner {
                    inner = elem.as_ref();
                }
                let base_elem_size = self.sizeof_type(inner).max(1);
                let total: usize = all_dims.iter().product::<usize>() * base_elem_size;
                let strides = Self::compute_strides_from_dims(&all_dims, base_elem_size);
                let elem_size = if strides.len() > 1 {
                    strides[0]
                } else {
                    base_elem_size
                };
                return (total, elem_size, true, false, strides);
            } else if is_ctype_array && !is_ts_array {
                // Typedef'd array (e.g., va_list = CType::Array(Char, 24))
                let all_dims = Self::collect_ctype_array_dims(&resolved_ctype);
                let base_elem_size = Self::ctype_innermost_elem_size(
                    &resolved_ctype,
                    &self.types.borrow_struct_layouts(),
                );
                let total: usize = all_dims.iter().product::<usize>() * base_elem_size;
                let strides = Self::compute_strides_from_dims(&all_dims, base_elem_size);
                let elem_size = if strides.len() > 1 {
                    strides[0]
                } else {
                    base_elem_size
                };
                return (total, elem_size, true, false, strides);
            }
        }

        // Check for array declarators - collect all dimensions
        let array_dims = self.collect_derived_array_dims(derived);

        if !array_dims.is_empty() {
            let has_func_ptr = derived.iter().any(|d| {
                matches!(
                    d,
                    DerivedDeclarator::Function(..) | DerivedDeclarator::FunctionPointer(..)
                )
            });
            // Account for array dimensions in the type specifier itself
            // Check both TypeSpecifier::Array and CType::Array (for typedef'd arrays)
            let type_dims = if matches!(ts, TypeSpecifier::Array(_, _)) {
                self.collect_type_array_dims(ts)
            } else if matches!(resolved_ctype, CType::Array(_, _)) {
                Self::collect_ctype_array_dims(&resolved_ctype)
            } else {
                vec![]
            };

            let base_elem_size = if has_func_ptr {
                crate::common::types::target_ptr_size()
            } else if !type_dims.is_empty() {
                // Use CType for innermost element size (works for both direct and typedef'd arrays)
                Self::ctype_innermost_elem_size(
                    &resolved_ctype,
                    &self.types.borrow_struct_layouts(),
                )
            } else {
                resolved_ctype
                    .size_ctx(&*self.types.borrow_struct_layouts())
                    .max(1)
            };

            // Combine: derived dims come first (outermost), then type dims
            let all_dims: Vec<usize> = array_dims
                .iter()
                .map(|d| d.unwrap_or(256))
                .chain(type_dims.iter().copied())
                .collect();

            // Compute total size = product of all dims * base_elem_size
            let total: usize = all_dims.iter().product::<usize>() * base_elem_size;

            // Compute strides: stride[i] = product of dims[i+1..] * base_elem_size
            let strides = Self::compute_strides_from_dims(&all_dims, base_elem_size);

            // elem_size is the stride of the outermost dimension (for 1D compat, it's base_elem_size)
            let elem_size = if strides.len() > 1 {
                strides[0]
            } else {
                base_elem_size
            };

            return (total, elem_size, true, false, strides);
        }

        // For struct/union types, use their layout size
        if let Some(layout) = self.get_struct_layout_for_type(ts) {
            return (layout.size, 0, false, false, vec![]);
        }
        // Also check CType for typedef'd structs/unions
        if resolved_ctype.is_struct_or_union() {
            if let Some(layout) = self.struct_layout_from_ctype(&resolved_ctype) {
                return (layout.size, 0, false, false, vec![]);
            }
        }

        // Regular scalar - use sizeof_type for the allocation size
        // Minimum 8 bytes on LP64 (to ensure stack alignment for loads/stores).
        // On ILP32, minimum 4 bytes (pointer-width).
        let min_alloc = if crate::common::types::target_is_32bit() {
            4
        } else {
            8
        };
        let scalar_size = resolved_ctype
            .size_ctx(&*self.types.borrow_struct_layouts())
            .max(min_alloc);
        (scalar_size, 0, false, false, vec![])
    }

    /// For Array(Array(Int, 3), 2), returns [2, 3] (but we skip the outermost
    /// since that comes from the derived declarator).
    fn collect_type_array_dims(&self, ts: &TypeSpecifier) -> Vec<usize> {
        let mut dims = Vec::new();
        let mut current_owned = ts.clone();
        loop {
            let resolved = self.resolve_type_spec(&current_owned);
            if let TypeSpecifier::Array(inner, Some(size_expr)) = &resolved {
                if let Some(n) = self.array_bound_elems(size_expr, 0) {
                    dims.push(n);
                }
                current_owned = inner.as_ref().clone();
            } else if let TypeSpecifier::TypedefName(name) = &resolved {
                // Follow typedef to CType for typedef'd arrays
                if let Some(ctype) = self.types.typedefs.get(name) {
                    if matches!(ctype, CType::Array(_, _)) {
                        dims.extend(Self::collect_ctype_array_dims(ctype));
                    }
                }
                break;
            } else {
                break;
            }
        }
        dims
    }

    /// Collect array dimensions from a CType::Array chain.
    /// For CType::Array(CType::Array(Int, Some(3)), Some(2)), returns [2, 3].
    fn collect_ctype_array_dims(ctype: &CType) -> Vec<usize> {
        let mut dims = Vec::new();
        let mut current = ctype;
        while let CType::Array(inner, size) = current {
            dims.push(size.unwrap_or(1));
            current = inner.as_ref();
        }
        dims
    }

    /// Get the innermost element size for a CType::Array chain.
    fn ctype_innermost_elem_size(
        ctype: &CType,
        layouts: &crate::common::fx_hash::FxHashMap<String, RcLayout>,
    ) -> usize {
        let mut current = ctype;
        while let CType::Array(inner, _) = current {
            current = inner.as_ref();
        }
        current.size_ctx(layouts).max(1)
    }

    /// Map an element size in bytes to an appropriate IrType.
    pub(super) fn ir_type_for_elem_size(&self, size: usize) -> IrType {
        match size {
            1 => IrType::I8,
            2 => IrType::I16,
            4 => IrType::I32,
            8 => IrType::I64,
            _ => crate::common::types::target_int_ir_type(),
        }
    }
}
