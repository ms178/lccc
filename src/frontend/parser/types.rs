// Type specifier parsing: handles all C type specifiers including struct/union/enum
// definitions, typedef names, and GNU extensions like typeof and _Complex.
//
// The main complexity here is that C allows type specifier tokens in any order
// (e.g., "long unsigned int" == "unsigned long int"), so we collect flags
// and resolve them at the end.

use super::ast::*;
use super::parse::{ModeKind, Parser, parsed_attr_flag};
use crate::common::fx_hash::FxHashMap;
use crate::common::source::Span;
use crate::common::types::AddressSpace;
use crate::frontend::lexer::token::TokenKind;

/// Collected type specifier flags during parsing.
///
/// C allows type specifier keywords in any order ("long unsigned int" ==
/// "unsigned long int"), so we accumulate boolean flags and a `long_count`
/// while scanning tokens, then resolve them into a concrete `TypeSpecifier`
/// via `Parser::resolve_type_flags`.
/// The four type-specifier tokens that name a type on their own and so used to
/// resolve *inside* the base-token loop: `__int128`, `__uint128_t`,
/// `_Float128`, and the decimal floating types.
///
/// They cannot `return` from there.  Returning skipped the trailing
/// qualifier/storage-class loop below, so `__int128 __seg_gs x` and
/// `_Float128 __seg_gs x` silently dropped the named address space (the
/// backend then emitted a plain, *unsegmented* access to a per-CPU object --
/// silent memory corruption, not a diagnostic), and `__int128 const x` lost
/// its `const`.  Recording the base kind in a flag and resolving it after the
/// same trailing loop every other base specifier uses keeps the parse
/// identical for the unqualified spelling and correct for the qualified one.
///
/// `Unsigned` may precede or follow the token (`unsigned __int128` /
/// `__int128 unsigned`), which the `has_signed`/`has_unsigned` flags already
/// carry; `__uint128_t` is unsigned by definition.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum WideBaseKind {
    #[default]
    None,
    Int128,
    UInt128,
    Float128,
    Decimal32,
    Decimal64,
    Decimal128,
}

#[derive(Default)]
struct TypeSpecFlags {
    has_void: bool,
    has_bool: bool,
    has_float: bool,
    has_float16: bool,
    has_bfloat16: bool,
    has_double: bool,
    has_complex: bool,
    has_char: bool,
    has_short: bool,
    has_int: bool,
    has_unsigned: bool,
    has_signed: bool,
    has_struct: bool,
    has_union: bool,
    has_enum: bool,
    has_typeof: bool,
    /// `typeof_unqual`: the expression type drops the named address space.
    typeof_unqual: bool,
    long_count: u32,
    /// Set by a self-contained wide base token; resolved after the trailing
    /// qualifier/storage-class loop so qualifiers and `__seg_gs` survive.
    wide_kind: WideBaseKind,
    typedef_name: Option<String>,
}

/// Pre-body state of one record definition, captured by
/// [`Parser::record_header`] and consumed by [`Parser::record_finish`].
/// The member-body trampoline in [`Parser::parse_struct_fields`] stacks these
/// so `struct { struct { ... } x; }` chains parse iteratively: one Rust stack
/// frame per top-level definition instead of one per nesting level
/// (gcc.c-torture/compile limits-structnest.c nests 10,000 deep).
struct RecordHeader {
    declaration_use_attrs: crate::common::declaration_use::DeclarationUse,
    record_use_attrs: crate::common::declaration_use::DeclarationUse,

    is_struct: bool,
    name: Option<String>,
    tag_span: Span,
    declaration_unused: bool,
    is_packed: bool,
    struct_aligned: Option<usize>,
    sso: Option<bool>,
    record_unused: bool,
    designated_init: bool,
    saved_pending_alignas: Option<usize>,
    saved_pending_alignas_type: Option<TypeSpecifier>,
}

/// One suspended level of the record-body trampoline.  Pushed when a member's
/// type is a nested record DEFINITION, popped when that definition's body
/// closes.  Holds the nested definition's [`RecordHeader`] (finished at pop)
/// plus the paused parent body-loop state, so the parent member's declarators
/// (`} y;`) parse exactly as in the recursive formulation.
struct RecordLevel {
    /// The nested definition whose body the trampoline is now parsing.
    nested_header: RecordHeader,
    /// Body-boundary parser state of the nested definition's body (the
    /// `parse_struct_fields` entry/exit contract, saved at push and restored
    /// at pop, plus `parse_struct_or_union`'s `parsing_const` wrap).
    nested_body_saved_const: bool,
    nested_body_outer_volatile: bool,
    nested_body_outer_atomic: bool,
    nested_body_outer_const: bool,
    nested_body_outer_pointer_const: bool,
    nested_body_outer_counted_by: Option<String>,
    nested_body_outer_vector_size: Option<usize>,
    nested_body_outer_vector_size_expr: Option<Box<Expr>>,
    nested_body_outer_ext_vector_nelem: Option<usize>,
    /// The calling-convention attributes of the member whose type the
    /// nested definition is: for its declarators, not the nested members.
    nested_body_outer_conventions: super::parse::PendingConventions,
    /// Paused parent body-loop state.
    parent_fields: Vec<StructFieldDecl>,
    parent_open: Span,
    parent_pos_before: usize,
    parent_pre_spec_packed: bool,
}

impl Parser {
    /// Parse a complete type specifier. Returns None if no type specifier found.
    ///
    /// Handles arbitrary ordering of type keywords (C allows "long unsigned int"
    /// or "unsigned long int"), struct/union/enum definitions, typedef names,
    /// typeof expressions, and _Complex types.
    pub(super) fn parse_type_specifier(&mut self) -> Option<TypeSpecifier> {
        self.attrs.spec_type_unused = false;
        self.skip_gcc_extensions();
        // Where this specifier list starts, for the implicit-int diagnostic
        // below: the declaration it belongs to is what needs the position.
        let specifier_start = self.peek_span();

        let mut flags = TypeSpecFlags::default();
        let mut mode_kind: Option<ModeKind> = None;
        let mut any_base_specifier = false;
        let mut any_storage_class = false;
        let mut saw_auto = false;

        // Collect qualifiers, storage classes, and type specifiers
        loop {
            match self.peek() {
                // Qualifiers
                TokenKind::Const => {
                    self.advance();
                    self.attrs.set_const(true);
                }
                // C23 `constexpr` (6.7.1): the object is const and its
                // initializer a constant expression.
                TokenKind::Constexpr => {
                    self.advance();
                    self.attrs.set_const(true);
                    self.attrs.set_constexpr(true);
                    if saw_auto && any_base_specifier {
                        self.attrs.mark_constexpr_last();
                    }
                    any_storage_class = true;
                }
                TokenKind::Volatile => {
                    self.advance();
                    self.attrs.set_volatile(true);
                    self.attrs.volatile_from_stars = false;
                }
                TokenKind::Restrict => {
                    self.advance();
                    self.attrs.set_restrict(true);
                }
                TokenKind::Register => {
                    self.advance();
                    any_storage_class = true;
                }
                // `auto` shares `register`'s token position, and for a variable
                // both are type-irrelevant -- but at block scope on a *function*
                // `auto` is load-bearing: C11 6.7.1p5 makes every block-scope
                // function declaration *without* `auto` denote the
                // externally-visible entity, and GNU C uses `auto` to spell a
                // nested function, i.e. a distinct entity whose prototype must
                // never retype the outer one. Dropping the fact here is what
                // forced sema to guess with type inequality instead (F01).
                TokenKind::Auto => {
                    self.advance();
                    any_storage_class = true;
                    saw_auto = true;
                    self.attrs.set_nested_fn(true);
                }
                TokenKind::Noreturn => {
                    self.advance();
                    self.attrs.set_noreturn(true);
                }
                // GCC named address space qualifiers (__seg_gs / __seg_fs)
                TokenKind::SegGs => {
                    self.advance();
                    self.attrs.parsing_address_space = AddressSpace::SegGs;
                }
                TokenKind::SegFs => {
                    self.advance();
                    self.attrs.parsing_address_space = AddressSpace::SegFs;
                }
                // __auto_type - GCC extension: type inferred from initializer
                TokenKind::AutoType => {
                    self.advance();
                    return Some(TypeSpecifier::AutoType);
                }
                TokenKind::Inline => {
                    self.advance();
                    self.attrs.set_inline(true);
                }
                // Storage classes
                TokenKind::Static => {
                    self.advance();
                    self.attrs.set_static(true);
                    any_storage_class = true;
                }
                TokenKind::Extern => {
                    self.advance();
                    self.attrs.set_extern(true);
                    any_storage_class = true;
                }
                TokenKind::Typedef => {
                    self.advance();
                    self.attrs.set_typedef(true);
                    any_storage_class = true;
                }
                // Thread-local storage class (__thread / _Thread_local)
                TokenKind::ThreadLocal => {
                    self.advance();
                    self.attrs.set_thread_local(true);
                    any_storage_class = true;
                }
                // _Complex modifier
                TokenKind::Complex => {
                    self.advance();
                    flags.has_complex = true;
                    any_base_specifier = true;
                }
                // GNU extensions
                TokenKind::Attribute => {
                    let (_, aligned, mk, _, _) = self.parse_gcc_attributes_spec();
                    mode_kind = mode_kind.or(mk);
                    if let Some(a) = aligned {
                        self.attrs.parsed_alignas =
                            Some(self.attrs.parsed_alignas.map_or(a, |prev| prev.max(a)));
                    }
                    // parse_gcc_attributes already sets self.attrs.parsing_constructor/destructor
                }
                TokenKind::Extension => {
                    self.advance();
                }
                // _Atomic as type specifier: _Atomic(type-name)
                // C11 §6.7.2.4: _Atomic(T) is a type specifier equivalent to T
                // with atomic qualification. The specifier is the inner
                // type; the qualification travels in the flag.
                TokenKind::Atomic => {
                    self.advance();
                    // `CType` has no atomic variant; the flag is the record
                    // (`DeclAttributes::base_atomic` and `object_atomic`),
                    // which sema writes into the qualifier bits of the type.
                    self.attrs.set_atomic(true);
                    // What is tracked is how the object is accessed, and an
                    // atomic object is accessed as a volatile one is: where
                    // the program reads or writes it, and as often (see
                    // `ParsedDeclAttrs::set_atomic`).
                    self.attrs.set_volatile(true);
                    if matches!(self.peek(), TokenKind::LParen) {
                        let open = self.peek_span();
                        self.advance(); // consume '('
                        // Save and restore const qualifier across inner type parse
                        // to prevent leakage (e.g., _Atomic(const int) should not
                        // make the outer declaration const).
                        let saved_const = self.attrs.parsing_const();
                        self.attrs.set_const(false);
                        // Scope the pending address-space qualifier: the
                        // `_Atomic(type-name)` argument is a nested type-name,
                        // so a `*` in its abstract declarator must not steal
                        // an enclosing declaration's `__seg_gs`/`__seg_fs`,
                        // and the enclosing qualifier must be restored on
                        // every exit below.
                        let enclosing_address_space =
                            std::mem::take(&mut self.attrs.parsing_address_space);
                        // ... and likewise a calling convention, in both
                        // directions (`parse_nested_type_name`).
                        let enclosing_conventions = self.attrs.take_conventions();
                        let inner = self.parse_type_specifier();
                        let inner_base_const = self.attrs.parsing_const();
                        self.attrs.set_const(saved_const);
                        if let Some(inner_type) = inner {
                            let (result, pointer_quals) =
                                self.parse_abstract_declarator_suffix_quals(inner_type);
                            self.attrs.parsing_address_space = enclosing_address_space;
                            self.attrs.restore_conventions(enclosing_conventions);
                            self.expect_closing(&TokenKind::RParen, open);
                            // `_Atomic(T *)` is an atomic POINTER: the
                            // qualifier belongs to the type the parentheses
                            // name, where `_Atomic T *` qualifies `T`. A bare
                            // `Pointer` specifier cannot say which was
                            // written -- a member's `_Atomic char *p` is
                            // folded into the same shape -- so the named type
                            // is kept as the unit `typeof(T *)` is: whatever
                            // qualifies the specifier then qualifies the
                            // pointer, by the rule every `typeof` and
                            // pointer typedef already follows. (`unqual`
                            // drops nothing here: the type name of an atomic
                            // specifier may not be qualified, C11 6.7.2.4p3.)
                            if matches!(result, TypeSpecifier::Pointer(..)) {
                                return Some(TypeSpecifier::TypeofType(
                                    Box::new(result),
                                    TypeofTypeQualifiers {
                                        base_const: inner_base_const,
                                        base_volatile: false,
                                        pointer_quals,
                                        unqual: true,
                                    },
                                ));
                            }
                            return Some(result);
                        }
                        // Fallback: if we can't parse a type, emit error and skip
                        let err_span = self.peek_span();
                        self.emit_error("expected type name in _Atomic(...)", err_span);
                        while !matches!(self.peek(), TokenKind::RParen | TokenKind::Eof) {
                            self.advance();
                        }
                        self.consume_if(&TokenKind::RParen);
                        self.attrs.parsing_address_space = enclosing_address_space;
                        self.attrs.restore_conventions(enclosing_conventions);
                        return Some(TypeSpecifier::Int);
                    }
                    // _Atomic without parens is a type qualifier; since we don't
                    // track atomic-ness, it falls through to continue collecting
                    // type specifiers.
                }
                // Alignas
                TokenKind::Alignas => {
                    self.advance();
                    if let Some(align) = self.parse_alignas_argument() {
                        self.attrs.parsed_alignas = Some(
                            self.attrs
                                .parsed_alignas
                                .map_or(align, |prev| prev.max(align)),
                        );
                    }
                }
                // Type specifier tokens
                TokenKind::Void => {
                    self.advance();
                    flags.has_void = true;
                    any_base_specifier = true;
                    break; // void can't combine with others
                }
                TokenKind::Char => {
                    self.advance();
                    flags.has_char = true;
                    any_base_specifier = true;
                    break; // char only combines with signed/unsigned
                }
                TokenKind::Short => {
                    self.advance();
                    flags.has_short = true;
                    any_base_specifier = true;
                }
                TokenKind::Int => {
                    self.advance();
                    flags.has_int = true;
                    any_base_specifier = true;
                }
                TokenKind::Long => {
                    self.advance();
                    flags.long_count += 1;
                    any_base_specifier = true;
                }
                TokenKind::Float => {
                    self.advance();
                    flags.has_float = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Double => {
                    self.advance();
                    flags.has_double = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Float16 => {
                    self.advance();
                    flags.has_float16 = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::BFloat16 => {
                    self.advance();
                    flags.has_bfloat16 = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Float128 => {
                    self.advance();
                    flags.wide_kind = WideBaseKind::Float128;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Decimal32 => {
                    self.advance();
                    flags.wide_kind = WideBaseKind::Decimal32;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Decimal64 => {
                    self.advance();
                    flags.wide_kind = WideBaseKind::Decimal64;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Decimal128 => {
                    self.advance();
                    flags.wide_kind = WideBaseKind::Decimal128;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Bool => {
                    self.advance();
                    flags.has_bool = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Signed => {
                    self.advance();
                    flags.has_signed = true;
                    any_base_specifier = true;
                }
                TokenKind::Unsigned => {
                    self.advance();
                    flags.has_unsigned = true;
                    any_base_specifier = true;
                }
                // __int128 can combine with signed/unsigned, `const`, and a
                // named address space -- all of which live in the trailing
                // loop or the qualifier collection, so record the base kind
                // and let `resolve_type_flags` decide sign and width.
                TokenKind::Int128 => {
                    let span = self.peek_span();
                    self.advance();
                    // GCC rejects __int128 on 32-bit targets
                    if crate::common::types::target_is_32bit() {
                        self.emit_error("__int128 is not supported on this target", span);
                        // Fall through with Int (to avoid cascading errors)
                        flags.has_int = true;
                        any_base_specifier = true;
                        break;
                    }
                    flags.wide_kind = WideBaseKind::Int128;
                    any_base_specifier = true;
                    break;
                }
                // __uint128_t is always unsigned
                TokenKind::UInt128 => {
                    let span = self.peek_span();
                    self.advance();
                    // GCC rejects __uint128_t on 32-bit targets
                    if crate::common::types::target_is_32bit() {
                        self.emit_error("__uint128_t is not supported on this target", span);
                        flags.has_unsigned = true;
                        any_base_specifier = true;
                        break;
                    }
                    flags.wide_kind = WideBaseKind::UInt128;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Struct => {
                    self.advance();
                    flags.has_struct = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Union => {
                    self.advance();
                    flags.has_union = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Enum => {
                    self.advance();
                    flags.has_enum = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Typeof | TokenKind::TypeofUnqual => {
                    flags.typeof_unqual = matches!(self.peek(), TokenKind::TypeofUnqual);
                    self.advance();
                    flags.has_typeof = true;
                    any_base_specifier = true;
                    break;
                }
                TokenKind::Builtin => {
                    if !any_base_specifier {
                        flags.typedef_name = Some("__builtin_va_list".to_string());
                        self.advance();
                        any_base_specifier = true;
                        break;
                    } else {
                        break;
                    }
                }
                // ISO C _FloatN/_FloatNx types (GCC 7+). On x86-64 these have
                // the same formats as existing types, so they map directly:
                // _Float32==float, _Float64==double, _Float32x==double,
                // _Float64x==long double (80-bit x87). (_Float128 has its own
                // TokenKind::Float128 and is a distinct binary128 type.)
                TokenKind::Identifier(name)
                    if matches!(
                        name.as_str(),
                        "_Float32" | "_Float64" | "_Float32x" | "_Float64x"
                    ) =>
                {
                    let nm = name.clone();
                    if !any_base_specifier {
                        self.advance();
                        any_base_specifier = true;
                        match nm.as_str() {
                            "_Float32" => {
                                flags.has_float = true;
                            }
                            "_Float64" | "_Float32x" => {
                                flags.has_double = true;
                            }
                            _ => {
                                flags.has_double = true;
                            }
                        }
                        break;
                    } else {
                        break;
                    }
                }
                TokenKind::Identifier(name)
                    if self.typedefs.contains(name) && !self.shadowed_typedefs.contains(name) =>
                {
                    if !any_base_specifier {
                        let name = name.clone();
                        let use_span = self.peek_span();
                        if let Some(trace) = self.typedef_diagnostics.get_mut(&name) {
                            trace.used = true;
                            self.diagnostics.diagnose_attribute_use(
                                &name,
                                &trace.attrs,
                                use_span,
                                None,
                            );
                        }
                        self.apply_typedef_qualifiers(&name);
                        flags.typedef_name = Some(name);
                        self.advance();
                        any_base_specifier = true;
                        break;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }

        // After the main loop, collect trailing specifiers that can follow
        // certain base types (e.g., "short unsigned int", "double long", "float _Complex")
        self.collect_trailing_specifiers(&mut flags, &mut mode_kind);

        if !any_base_specifier {
            // C89 implicit int: if a storage class specifier was consumed but no
            // type specifier was found, the type defaults to int.
            // E.g., "static x = 5;" means "static int x = 5;",
            //       "register y;" means "register int y;".
            // C23 6.7.10: `auto` with no type specifier infers the type from
            // the initializer, exactly as GNU `__auto_type` (arrays and
            // functions decay). Before C23 it is implicit int.
            if saw_auto && self.c23 {
                self.attrs.set_c23_auto(true);
                return Some(TypeSpecifier::AutoType);
            }
            if any_storage_class {
                // A declaration that names a storage class and no type is the
                // C89 "implicit int" shape (`static x = 5;`, `register y;`,
                // and `auto x = 3;` before C23 gave that spelling a meaning of
                // its own).  Whether the dialect still allows it is the
                // diagnostic engine's decision -- `-Wimplicit-int` is an error
                // from C99 on and a warning under `-std=c89`, which is exactly
                // what gcc 16.2 and clang 23 do -- so the parser states the
                // fact and lets that policy apply.
                self.diagnostics.warning_with_kind(
                    "type defaults to 'int'",
                    specifier_start,
                    crate::common::error::WarningKind::ImplicitInt,
                );
                return Some(TypeSpecifier::Int);
            }
            return None;
        }

        // Resolve collected flags into a TypeSpecifier
        let base = self.resolve_type_flags(&flags);

        // Handle trailing _Complex, qualifiers, and storage classes after the base type
        let base = self.consume_trailing_qualifiers(base);

        // Apply __attribute__((mode(...))): transform type to the specified bit-width
        let base = if let Some(mk) = mode_kind {
            mk.apply(base)
        } else {
            base
        };

        Some(base)
    }

    /// Collect additional type specifier tokens that follow the initial base type.
    /// E.g., "short" can be followed by "unsigned int", "double" by "long",
    /// "float" by "_Complex".
    fn collect_trailing_specifiers(
        &mut self,
        flags: &mut TypeSpecFlags,
        mode_kind: &mut Option<ModeKind>,
    ) {
        if flags.has_char
            || flags.has_short
            || flags.has_int
            || flags.long_count > 0
            || flags.wide_kind != WideBaseKind::None
        {
            // A wide base token (`__int128`, `__uint128_t`, `_Float128`,
            // `_Decimal*`) joins this loop because it is the one that accepts
            // the full trailing set: signed/unsigned, qualifiers, `__seg_gs`,
            // storage classes and attributes.  Returning directly from the
            // base loop used to skip all of it.
            loop {
                match self.peek() {
                    TokenKind::Signed => {
                        self.advance();
                        flags.has_signed = true;
                    }
                    TokenKind::Unsigned => {
                        self.advance();
                        flags.has_unsigned = true;
                    }
                    TokenKind::Int => {
                        self.advance();
                        flags.has_int = true;
                    }
                    TokenKind::Long => {
                        self.advance();
                        flags.long_count += 1;
                    }
                    TokenKind::Short => {
                        self.advance();
                        flags.has_short = true;
                    }
                    TokenKind::Char => {
                        self.advance();
                        flags.has_char = true;
                    }
                    TokenKind::Complex => {
                        self.advance();
                        flags.has_complex = true;
                    }
                    // Qualifiers after the base type (`char const c`) are the
                    // declaration's, exactly as before it.
                    TokenKind::Const
                    | TokenKind::Constexpr
                    | TokenKind::Volatile
                    | TokenKind::Restrict => {
                        self.consume_qualifier_after_base();
                    }
                    TokenKind::SegGs => {
                        self.advance();
                        self.attrs.parsing_address_space = AddressSpace::SegGs;
                    }
                    TokenKind::SegFs => {
                        self.advance();
                        self.attrs.parsing_address_space = AddressSpace::SegFs;
                    }
                    TokenKind::Static => {
                        self.advance();
                        self.attrs.set_static(true);
                    }
                    TokenKind::Extern => {
                        self.advance();
                        self.attrs.set_extern(true);
                    }
                    TokenKind::Register => {
                        self.advance();
                    }
                    // `auto` shares `register`'s token position, and for a variable both are
                    // type-irrelevant -- but at block scope on a *function* `auto` is load-bearing:
                    // C11 6.7.1p5 makes every block-scope function declaration *without* `auto`
                    // denote the externally-visible entity, and GNU C uses `auto` to spell a
                    // nested function, i.e. a distinct entity whose prototype must never retype
                    // the outer one. Dropping the fact here is what forced sema to guess with type
                    // inequality instead (F01), and guessing is how the miscompile survived.
                    TokenKind::Auto => {
                        self.advance();
                        self.attrs.set_nested_fn(true);
                    }
                    TokenKind::ThreadLocal => {
                        self.advance();
                        self.attrs.set_thread_local(true);
                    }
                    TokenKind::Noreturn => {
                        self.advance();
                        self.attrs.set_noreturn(true);
                    }
                    TokenKind::Inline => {
                        self.advance();
                        self.attrs.set_inline(true);
                    }
                    TokenKind::Attribute => {
                        let (_, aligned, mk, _, _) = self.parse_gcc_attributes_spec();
                        *mode_kind = mode_kind.or(mk);
                        if let Some(a) = aligned {
                            self.attrs.parsed_alignas =
                                Some(self.attrs.parsed_alignas.map_or(a, |prev| prev.max(a)));
                        }
                    }
                    TokenKind::Extension => {
                        self.advance();
                    }
                    _ => break,
                }
            }
        } else if flags.has_float || flags.has_float16 || flags.has_bfloat16 {
            // "float" / "_Float16" / "__bf16" can be followed by qualifiers, storage class, and attributes
            loop {
                match self.peek() {
                    TokenKind::Complex if flags.has_float => {
                        self.advance();
                        flags.has_complex = true;
                    }
                    // Qualifiers after the base type (`char const c`) are the
                    // declaration's, exactly as before it.
                    TokenKind::Const
                    | TokenKind::Constexpr
                    | TokenKind::Volatile
                    | TokenKind::Restrict => {
                        self.consume_qualifier_after_base();
                    }
                    TokenKind::SegGs => {
                        self.advance();
                        self.attrs.parsing_address_space = AddressSpace::SegGs;
                    }
                    TokenKind::SegFs => {
                        self.advance();
                        self.attrs.parsing_address_space = AddressSpace::SegFs;
                    }
                    TokenKind::Static => {
                        self.advance();
                        self.attrs.set_static(true);
                    }
                    TokenKind::Extern => {
                        self.advance();
                        self.attrs.set_extern(true);
                    }
                    TokenKind::Register => {
                        self.advance();
                    }
                    // `auto` shares `register`'s token position, and for a variable both are
                    // type-irrelevant -- but at block scope on a *function* `auto` is load-bearing:
                    // C11 6.7.1p5 makes every block-scope function declaration *without* `auto`
                    // denote the externally-visible entity, and GNU C uses `auto` to spell a
                    // nested function, i.e. a distinct entity whose prototype must never retype
                    // the outer one. Dropping the fact here is what forced sema to guess with type
                    // inequality instead (F01), and guessing is how the miscompile survived.
                    TokenKind::Auto => {
                        self.advance();
                        self.attrs.set_nested_fn(true);
                    }
                    TokenKind::ThreadLocal => {
                        self.advance();
                        self.attrs.set_thread_local(true);
                    }
                    TokenKind::Noreturn => {
                        self.advance();
                        self.attrs.set_noreturn(true);
                    }
                    TokenKind::Inline => {
                        self.advance();
                        self.attrs.set_inline(true);
                    }
                    TokenKind::Extension => {
                        self.advance();
                    }
                    _ => break,
                }
            }
        } else if flags.has_double {
            // "double" can be followed by "long", "_Complex", and storage class / qualifiers
            loop {
                match self.peek() {
                    TokenKind::Long => {
                        self.advance();
                        flags.long_count += 1;
                    }
                    TokenKind::Complex => {
                        self.advance();
                        flags.has_complex = true;
                    }
                    // Qualifiers after the base type (`char const c`) are the
                    // declaration's, exactly as before it.
                    TokenKind::Const
                    | TokenKind::Constexpr
                    | TokenKind::Volatile
                    | TokenKind::Restrict => {
                        self.consume_qualifier_after_base();
                    }
                    TokenKind::SegGs => {
                        self.advance();
                        self.attrs.parsing_address_space = AddressSpace::SegGs;
                    }
                    TokenKind::SegFs => {
                        self.advance();
                        self.attrs.parsing_address_space = AddressSpace::SegFs;
                    }
                    TokenKind::Static => {
                        self.advance();
                        self.attrs.set_static(true);
                    }
                    TokenKind::Extern => {
                        self.advance();
                        self.attrs.set_extern(true);
                    }
                    TokenKind::Register => {
                        self.advance();
                    }
                    // `auto` shares `register`'s token position, and for a variable both are
                    // type-irrelevant -- but at block scope on a *function* `auto` is load-bearing:
                    // C11 6.7.1p5 makes every block-scope function declaration *without* `auto`
                    // denote the externally-visible entity, and GNU C uses `auto` to spell a
                    // nested function, i.e. a distinct entity whose prototype must never retype
                    // the outer one. Dropping the fact here is what forced sema to guess with type
                    // inequality instead (F01), and guessing is how the miscompile survived.
                    TokenKind::Auto => {
                        self.advance();
                        self.attrs.set_nested_fn(true);
                    }
                    TokenKind::ThreadLocal => {
                        self.advance();
                        self.attrs.set_thread_local(true);
                    }
                    TokenKind::Noreturn => {
                        self.advance();
                        self.attrs.set_noreturn(true);
                    }
                    TokenKind::Inline => {
                        self.advance();
                        self.attrs.set_inline(true);
                    }
                    TokenKind::Extension => {
                        self.advance();
                    }
                    _ => break,
                }
            }
        }
    }

    /// Resolve the collected type specifier flags into a concrete TypeSpecifier.
    fn resolve_type_flags(&mut self, flags: &TypeSpecFlags) -> TypeSpecifier {
        let TypeSpecFlags {
            has_void,
            has_bool,
            has_float,
            has_float16,
            has_bfloat16,
            has_double,
            has_complex,
            has_char,
            has_short,
            has_int: _,
            has_unsigned,
            has_signed,
            has_struct,
            has_union,
            has_enum,
            has_typeof,
            typeof_unqual,
            long_count,
            wide_kind,
            ref typedef_name,
        } = *flags;
        // A self-contained wide base token outranks every other base flag:
        // `__int128 unsigned` is `unsigned __int128`, and no combination with
        // `long`/`int` is meaningful.  Resolving it here (rather than inside
        // the base-token loop) is what keeps the trailing qualifiers -- and
        // above all `__seg_gs` -- on the type.
        match wide_kind {
            WideBaseKind::Float128 => return TypeSpecifier::Float128,
            WideBaseKind::Decimal32 => return TypeSpecifier::Decimal32,
            WideBaseKind::Decimal64 => return TypeSpecifier::Decimal64,
            WideBaseKind::Decimal128 => return TypeSpecifier::Decimal128,
            WideBaseKind::UInt128 => return TypeSpecifier::UnsignedInt128,
            WideBaseKind::Int128 => {
                // `unsigned __int128` and `__int128 unsigned` both arrive with
                // `has_unsigned` set: `Unsigned` is accepted on either side of
                // the base token.
                return if has_unsigned {
                    TypeSpecifier::UnsignedInt128
                } else {
                    TypeSpecifier::Int128
                };
            }
            WideBaseKind::None => {}
        }
        if has_void {
            TypeSpecifier::Void
        } else if has_bool {
            TypeSpecifier::Bool
        } else if has_float16 {
            TypeSpecifier::Float16
        } else if has_bfloat16 {
            TypeSpecifier::BFloat16
        } else if has_float {
            if has_complex {
                TypeSpecifier::ComplexFloat
            } else {
                TypeSpecifier::Float
            }
        } else if has_double {
            if has_complex {
                if long_count > 0 {
                    TypeSpecifier::ComplexLongDouble
                } else {
                    TypeSpecifier::ComplexDouble
                }
            } else if long_count > 0 {
                TypeSpecifier::LongDouble
            } else {
                TypeSpecifier::Double
            }
        } else if has_complex && !has_struct && !has_union && !has_enum {
            // standalone _Complex defaults to _Complex double
            TypeSpecifier::ComplexDouble
        } else if has_struct {
            self.parse_struct_or_union(true)
        } else if has_union {
            self.parse_struct_or_union(false)
        } else if has_enum {
            self.parse_enum_specifier()
        } else if has_typeof {
            self.parse_typeof_specifier(typeof_unqual)
        } else if let Some(name) = typedef_name {
            TypeSpecifier::TypedefName(name.clone())
        } else if has_char {
            if has_unsigned {
                TypeSpecifier::UnsignedChar
            } else {
                // C11 6.7.2p5 + 6.2.5p15: plain char's signedness is
                // target-defined (unsigned on AArch64/RISC-V SysV, signed on
                // x86), yet char, signed char and unsigned char are three
                // distinct types. Resolve the representation here so no later
                // layer needs the flag; the alias variants carry identity.
                let unsigned_target = crate::common::types::char_is_unsigned();
                match (has_signed, unsigned_target) {
                    // plain `char`, unsigned target: unsigned layout, plain identity
                    (false, true) => TypeSpecifier::PlainUnsignedChar,
                    // plain `char`, signed target
                    (false, false) => TypeSpecifier::Char,
                    // explicit `signed char`, signed target: distinct from plain
                    (true, false) => TypeSpecifier::SignedChar,
                    // explicit `signed char`, unsigned target
                    (true, true) => TypeSpecifier::Char,
                }
            }
        } else if has_short {
            if has_unsigned {
                TypeSpecifier::UnsignedShort
            } else {
                TypeSpecifier::Short
            }
        } else if long_count >= 2 {
            if has_unsigned {
                TypeSpecifier::UnsignedLongLong
            } else {
                TypeSpecifier::LongLong
            }
        } else if long_count == 1 {
            if has_unsigned {
                TypeSpecifier::UnsignedLong
            } else {
                TypeSpecifier::Long
            }
        } else if has_unsigned {
            TypeSpecifier::UnsignedInt
        } else {
            // signed, int, or signed int
            TypeSpecifier::Int
        }
    }

    /// Parse a struct or union definition/reference.

    /// True when the type specifier names (or defines) an enum type.  The
    /// parser-level evaluator has no enum tag registry, so any enum-shaped
    /// alignof must be answered by sema (which resolves the compatible type
    /// from the completed definition).
    ///
    /// Memoised on each record DEFINITION's `(file_id, start)` span: the old
    /// un-memoised walker re-traversed the full nested-record subtree at every
    /// level of `struct { struct { ... } }` depth, which was quadratic in the
    /// nesting depth (limits-structnest.c: 10k levels).  Each definition now
    /// computes its enum-containment exactly once.
    pub(super) fn type_spec_has_enum_tag(&mut self, ts: &TypeSpecifier) -> bool {
        Self::type_spec_has_enum_tag_cached(ts, &mut self.record_has_enum_cache)
    }

    fn type_spec_has_enum_tag_cached(
        ts: &TypeSpecifier,
        cache: &mut FxHashMap<(u32, u32), bool>,
    ) -> bool {
        match ts {
            TypeSpecifier::Enum(.., _) => true,
            TypeSpecifier::Pointer(inner, _) => Self::type_spec_has_enum_tag_cached(inner, cache),
            TypeSpecifier::Array(inner, _) => Self::type_spec_has_enum_tag_cached(inner, cache),
            TypeSpecifier::TypeofType(inner, _) => {
                Self::type_spec_has_enum_tag_cached(inner, cache)
            }
            // A record with an enum field inherits the range-dependence: the
            // field's alignment is the completed enum's alignment.
            TypeSpecifier::Struct(_, Some(fields), .., tag_span)
            | TypeSpecifier::Union(_, Some(fields), .., tag_span) => {
                let key = (tag_span.file_id, tag_span.start);
                if let Some(&v) = cache.get(&key) {
                    return v;
                }
                let v = fields
                    .iter()
                    .any(|f| Self::type_spec_has_enum_tag_cached(&f.type_spec, cache));
                cache.insert(key, v);
                v
            }
            _ => false,
        }
    }

    /// Parse a struct or union definition/reference.
    fn parse_struct_or_union(&mut self, is_struct: bool) -> TypeSpecifier {
        // Type-budget frame: nested struct/union DEFINITIONS used to recurse
        // one frame per level (`struct { struct { ... int x; } s; }`); on
        // exhaustion return a placeholder WITHOUT consuming tokens -- the
        // budget diagnostic is already the TU verdict and the callers'
        // progress guarantees unwind the rest.  Bodies reached through a
        // member's type are parsed ITERATIVELY now (see parse_struct_fields'
        // level stack), so this frame is charged only for definitions in
        // non-member positions (function parameters, initializers, ...).
        if !self.enter_record_frame(self.peek_span()) {
            return TypeSpecifier::Int;
        }
        let header = self.record_header(is_struct);
        let fields = if matches!(self.peek(), TokenKind::LBrace) {
            // Save and restore parsing_const across struct field parsing.
            // Field types may contain `const` (e.g., `const int *p`), and without
            // this save/restore the const from field types leaks into the outer
            // declaration, incorrectly marking non-const variables as const.
            let saved_const = self.attrs.parsing_const();
            let f = self.parse_struct_fields();
            self.attrs.set_const(saved_const);
            Some(f)
        } else {
            None
        };
        let ts = self.record_finish(header, fields);
        self.exit_parser_frame();
        ts
    }

    /// Pre-body half of a record definition: attributes, tag, and the parser
    /// state that must be handed back after the body.  Split out of
    /// parse_struct_or_union so the member-body trampoline in
    /// parse_struct_fields can stack these and parse nested definitions
    /// iteratively (one Rust stack frame per top-level definition instead of
    /// one per nesting level -- gcc.c-torture limits-structnest.c nests
    /// 10,000 deep).
    fn record_header(&mut self, is_struct: bool) -> RecordHeader {
        let mut tag_span = self.peek_span();
        let declaration_use_attrs = std::mem::take(&mut self.attrs.use_attrs);
        // GNU `unused` on the record (`struct S { ... } __maybe_unused;`) is a
        // property of the TYPE: no variable of exactly that type is reported
        // as unused (GCC manual, Common Type Attributes). It used to land in
        // the declaration's own flag, which a definition without declarators
        // drops, so each such variable was reported: 23 false
        // `-Wunused-const-variable` in amdgpu's `*_ip_offset.h` alone.
        let declaration_unused = self.attrs.parsing_maybe_unused();
        self.attrs.set_maybe_unused(false);
        let (mut is_packed, mut struct_aligned, _, _, mut sso) = self.parse_record_attributes();
        let name = if let TokenKind::Identifier(n) = self.peek() {
            let n = n.clone();
            tag_span = self.peek_span();
            self.advance();
            Some(n)
        } else {
            None
        };
        let (packed2, aligned2, _, _, sso2) = self.parse_record_attributes();
        let record_unused = self.attrs.parsing_maybe_unused();
        let record_use_attrs = std::mem::take(&mut self.attrs.use_attrs);
        let definition = matches!(self.peek(), TokenKind::LBrace | TokenKind::Semicolon);
        self.record_tag_diagnostic(name.as_deref(), definition, &record_use_attrs, tag_span);
        is_packed = is_packed || packed2;
        if aligned2.is_some() {
            struct_aligned = aligned2;
        }
        if sso2.is_some() {
            sso = sso2;
        }
        // An alignment attribute parsed BEFORE the `struct` keyword
        // (`__attribute__((aligned(N))) struct T { ... } member;`) belongs to
        // the DECLARATION that follows the struct body — GCC applies it to
        // the member declarator, never to the nested struct's own members.
        // Without this save/restore the pending value leaked into the body's
        // field parsing and landed on the nested struct's first field,
        // inflating the nested type's size and alignment
        // (gcc.c-torture/execute pr82210.c: `aligned(16) struct T { short
        // c; } a[size];` made sizeof(struct T) = 16 instead of 2, so the
        // VLA member spanned 8x the bytes and every later offset was wrong).
        let designated_init = self.attrs.parsing_designated_init();
        self.attrs.set_designated_init(false);
        let saved_pending_alignas = self.attrs.parsed_alignas.take();
        let saved_pending_alignas_type = self.attrs.parsed_alignas_type.take();
        RecordHeader {
            declaration_use_attrs,
            record_use_attrs,
            is_struct,
            name,
            tag_span,
            declaration_unused,
            is_packed,
            struct_aligned,
            sso,
            record_unused,
            designated_init,
            saved_pending_alignas,
            saved_pending_alignas_type,
        }
    }

    /// Post-body half of a record definition: trailing attributes, the
    /// TypeSpecifier, tag-alignment caching, and the unused verdict.  The
    /// caller owns the type-budget frame (enter/exit around the whole
    /// definition); the body trampoline calls this WITHOUT a frame per
    /// nested level.
    fn record_finish(
        &mut self,
        header: RecordHeader,
        fields: Option<Vec<StructFieldDecl>>,
    ) -> TypeSpecifier {
        let RecordHeader {
            declaration_use_attrs,
            mut record_use_attrs,
            is_struct,
            name,
            tag_span,
            declaration_unused,
            mut is_packed,
            mut struct_aligned,
            mut sso,
            mut record_unused,
            mut designated_init,
            saved_pending_alignas,
            saved_pending_alignas_type,
        } = header;
        // Body parsed: hand the pending alignment back to the declarator
        // parsing that follows (post-body `__attribute__((aligned(N)))`
        // attributes read below apply to the struct type itself, matching
        // GCC's `struct T { ... } __attribute__((aligned(N)));` semantics).
        self.attrs.parsed_alignas = saved_pending_alignas;
        self.attrs.parsed_alignas_type = saved_pending_alignas_type;
        // A member's `unused` is the member's, not the record's.
        self.attrs.set_maybe_unused(false);
        // A calling convention named behind the body is named for the
        // record, which has none: GCC says so and ignores the attribute.
        // It is not the convention of a function the declaration goes on
        // to declare (`struct S { ... } __attribute__((regparm(3))) *f(int);`
        // takes its argument on the stack), whose own stays pending.
        let declaration_conventions = fields.is_some().then(|| self.attrs.take_conventions());
        let attributes_span = self.peek_span();
        self.attrs.use_attrs = Default::default();
        let (packed3, aligned3, _, _, sso3) = self.parse_record_attributes();
        record_use_attrs.merge(&std::mem::take(&mut self.attrs.use_attrs));
        if fields.is_some() {
            if let Some(name) = &name
                && let Some((_, _, attrs)) = self.tag_diagnostics.get_mut(name)
            {
                attrs.merge(&record_use_attrs);
            }
        }
        self.attrs.use_attrs = declaration_use_attrs;
        if let Some(pending) = declaration_conventions {
            if let Some(name) = self.attrs.take_conventions().attribute() {
                self.attribute_warning(
                    format!("'{name}' attribute only applies to function types"),
                    attributes_span,
                    false,
                );
            }
            self.attrs.restore_conventions(pending);
        }
        record_unused |= self.attrs.parsing_maybe_unused();
        // Without a body the attribute has no type to attach to and stays
        // with the declaration, as before.
        self.attrs
            .set_maybe_unused(declaration_unused || (record_unused && fields.is_none()));
        record_unused &= fields.is_some();
        if let Some(tag) = &name {
            if record_unused {
                self.unused_record_tags.insert(tag.clone());
            } else {
                record_unused = self.unused_record_tags.contains(tag);
            }
        }
        is_packed = is_packed || packed3;
        if aligned3.is_some() {
            struct_aligned = aligned3;
        }
        if sso3.is_some() {
            sso = sso3;
        }
        designated_init |= self.attrs.parsing_designated_init();
        self.attrs.set_designated_init(false);
        if designated_init && !is_struct {
            self.emit_error(
                "'designated_init' attribute is only valid on 'struct' type".to_string(),
                self.peek_span(),
            );
        }
        // Bare `-fpack-struct`: the record is packed as if it carried
        // `__attribute__((packed))` (GCC's documented and measured
        // equivalence); an explicit member alignment still escapes it,
        // unlike the `=<n>` cap applied through `max_field_align` below.
        is_packed = is_packed || self.pack_struct_all;
        // Apply current #pragma pack alignment to struct definition
        let max_field_align = self.pragma_pack_align;
        // Both supported targets (x86-64, i686) are little-endian, so the
        // storage order is reversed exactly when "big-endian" was requested.
        // When a big-endian target is ever added, this must become
        // `sso == Some(!target_is_big_endian)`.
        let reverse_sso = sso == Some(true);
        let ts = if is_struct {
            TypeSpecifier::Struct(
                name,
                fields,
                is_packed,
                max_field_align,
                struct_aligned,
                Some(reverse_sso),
                designated_init,
                tag_span,
            )
        } else {
            TypeSpecifier::Union(
                name,
                fields,
                is_packed,
                max_field_align,
                struct_aligned,
                Some(reverse_sso),
                tag_span,
            )
        };
        // Record alignment for named struct/union definitions so that later
        // tag-only references (e.g., __alignof__(struct foo)) can look it up.
        // A definition containing an enum field is NOT cached: the field's
        // alignment follows the completed enum definition's value range
        // (sema's registry), which the parser cannot always see — caching a
        // 4-byte guess here made every later `_Alignof(struct WithEnum)` and
        // `_Static_assert(_Alignof(..) == 8)` answer 4 where GCC says 8.
        match &ts {
            TypeSpecifier::Struct(Some(tag), Some(_), ..)
            | TypeSpecifier::Union(Some(tag), Some(_), ..)
                if !self.type_spec_has_enum_tag(&ts) =>
            {
                // Pass the tag-alignment map so nested NAMED records already
                // defined (parsed inside-out) resolve in O(1) instead of
                // re-walking the whole chain at every level. This is what
                // keeps deep struct nesting linear instead of quadratic.
                // Only exact alignments are cached; an unknown one must stay
                // unknown for later tag-only references too.
                match Self::alignof_type_spec(&ts, Some(&self.struct_tag_alignments)) {
                    Some(align) => {
                        self.struct_tag_alignments.insert(tag.clone(), align);
                    }
                    None => {
                        self.struct_tag_alignments.remove(tag);
                    }
                }
            }
            _ => {}
        }
        // Last, so a nested definition's unused verdict never survives its
        // parent's: the parent's record_finish overwrites this assignment.
        self.attrs.spec_type_unused = record_unused;
        ts
    }

    /// Whether GCC exempts a variable declared with exactly this specifier
    /// (no pointer, array or function derivation) from the unused warnings:
    /// its record or typedef carries GNU `unused`. Read right after the
    /// specifier is parsed.
    pub(super) fn spec_names_unused_type(&self, spec: &TypeSpecifier) -> bool {
        match spec {
            TypeSpecifier::Struct(..) | TypeSpecifier::Union(..) => self.attrs.spec_type_unused,
            TypeSpecifier::TypedefName(name) => self.typedef_unused.contains(name),
            _ => false,
        }
    }

    /// Parse an enum definition/reference.
    fn parse_enum_specifier(&mut self) -> TypeSpecifier {
        let declaration_use_attrs = std::mem::take(&mut self.attrs.use_attrs);
        let mut tag_span = self.peek_span();
        let (mut is_packed, _, _, _, _) = self.parse_gcc_attributes();
        let name = if let TokenKind::Identifier(n) = self.peek() {
            let n = n.clone();
            tag_span = self.peek_span();
            self.advance();
            Some(n)
        } else {
            None
        };
        let (packed2, _, _, _, _) = self.parse_gcc_attributes();
        is_packed = is_packed || packed2;
        let underlying = self.parse_enum_underlying_type();
        let mut record_use_attrs = std::mem::take(&mut self.attrs.use_attrs);
        self.record_tag_diagnostic(
            name.as_deref(),
            matches!(self.peek(), TokenKind::LBrace | TokenKind::Semicolon),
            &record_use_attrs,
            tag_span,
        );
        let variants = if matches!(self.peek(), TokenKind::LBrace) {
            // Enumerators are registered incrementally inside parse_enum_variants
            // as each enumerator's own initializer finishes, matching C11 6.2.1p7.
            Some(self.parse_enum_variants())
        } else {
            None
        };
        let (packed3, _, _, _, _) = self.parse_gcc_attributes();
        is_packed = is_packed || packed3;
        record_use_attrs.merge(&std::mem::take(&mut self.attrs.use_attrs));
        if variants.is_some()
            && let Some(name) = &name
            && let Some((_, _, attrs)) = self.tag_diagnostics.get_mut(name)
        {
            attrs.merge(&record_use_attrs);
        }
        self.attrs.use_attrs = declaration_use_attrs;
        TypeSpecifier::Enum(name, variants, is_packed, underlying, tag_span)
    }

    /// C23 6.7.2.2: the optional `: specifier-qualifier-list` naming an
    /// enum's fixed underlying type. A `:` not followed by a type specifier
    /// is a bit-field width (`struct S { enum E : 3; };`) and is left alone.
    /// The type may only accompany a definition or stand alone (`enum E :
    /// int;`); validity of the type itself is sema's (GCC 16.2 wording).
    fn parse_enum_underlying_type(&mut self) -> Option<Box<TypeSpecifier>> {
        if !matches!(self.peek(), TokenKind::Colon) {
            return None;
        }
        let colon = self.pos;
        let span = self.peek_span();
        self.advance();
        if !self.is_type_specifier() {
            self.pos = colon;
            return None;
        }
        // The list's qualifiers and specifiers are its own, not those of the
        // declaration the enum specifier sits in.
        let enclosing = self.attrs.flags;
        let underlying = self.parse_type_specifier();
        self.attrs.flags = enclosing;
        if !matches!(self.peek(), TokenKind::LBrace | TokenKind::Semicolon) {
            self.emit_error("'enum' underlying type may not be specified here", span);
        }
        underlying.map(Box::new)
    }

    /// Parse typeof(expr) or typeof(type-name).
    fn parse_typeof_specifier(&mut self, unqual: bool) -> TypeSpecifier {
        let open = self.peek_span();
        self.expect_context(&TokenKind::LParen, "after 'typeof'");
        // Save attrs.flags so that storage-class specifiers from declarations
        // inside a statement expression (e.g., `typeof(({ extern void f(); x; }))`)
        // don't leak into the outer declaration.
        let saved_flags = self.attrs.flags;
        let save = self.pos;
        // Try parsing as a type first. parse_nested_type_name scopes the
        // pending address-space qualifier: an enclosing declaration's
        // `__seg_gs`/`__seg_fs` must survive a `*` inside this argument
        // (the kernel's `extern __seg_gs __typeof__(struct irq_stack *) x;`
        // shape), while a qualifier the argument sets itself still reaches
        // its own declarator. The restore happens inside the helper before
        // it returns, so the backtrack path below also sees the enclosing
        // state again.
        if self.is_type_specifier() {
            // The argument is a separate type name. In particular, an outer
            // `const typeof(int *)` qualifies the pointer; it is not a
            // `const` written on the argument's base `int`. Preserve the
            // argument's own base and pointer-level qualifiers before the
            // enclosing parser state is restored.
            self.attrs.flags &= !(parsed_attr_flag::CONST
                | parsed_attr_flag::VOLATILE
                | parsed_attr_flag::POINTER_CONST);
            if let Some((result_type, pointer_quals)) = self.parse_nested_type_name_with_quals() {
                if matches!(self.peek(), TokenKind::RParen) {
                    let base_const = self.attrs.parsing_const();
                    let base_volatile = self.attrs.parsing_volatile();
                    self.advance();
                    self.attrs.flags = saved_flags;
                    return TypeSpecifier::TypeofType(
                        Box::new(result_type),
                        TypeofTypeQualifiers {
                            base_const,
                            base_volatile,
                            pointer_quals,
                            unqual,
                        },
                    );
                }
            }
            // Didn't work as type, backtrack
            self.pos = save;
            self.attrs.flags = saved_flags;
            self.expect_context(&TokenKind::LParen, "after 'typeof'");
        }
        // Parse as expression
        let expr = self.parse_expr();
        self.expect_closing(&TokenKind::RParen, open);
        self.attrs.flags = saved_flags;
        TypeSpecifier::Typeof(Box::new(expr), unqual)
    }

    /// What the typedef `name` says of the object declared through it, taken
    /// into the specifiers that name it: its named address space, its base
    /// qualifiers and its object qualifiers.
    fn apply_typedef_qualifiers(&mut self, name: &str) {
        // A typedef carrying a named space qualifies its uses as if
        // `__seg_gs` were written there (C: the qualifier of `typedef int
        // __seg_gs T` is part of T). An explicit keyword qualifier on the
        // same declaration wins.
        if self.attrs.parsing_address_space == AddressSpace::Default {
            if let Some(&space) = self.typedef_object_spaces.get(name) {
                self.attrs.parsing_address_space = space;
            }
        }
        // A typedef name is a synonym for its declarator text (C 6.7.8), so
        // its qualifiers apply to the use. The base qualifier (`typedef
        // volatile int *VPI`: the pointee) is the specifier's; the object
        // qualifier (`typedef int *volatile VIP`) belongs to the declared
        // object and is applied by the declarator.
        self.attrs.set_typedef_use(true);
        // A `volatile` written before the name qualifies the type the name
        // stands for, whole (C11 6.7.3p9): with `typedef int (*fn_t)(int);`,
        // `volatile fn_t f` is `int (*volatile f)(int)`, an object
        // qualifier.  Read here, before the typedef's base brings the same
        // flag for what is the pointee's (`VPI p` declares a plain pointer);
        // one written behind the name is read where it is consumed
        // (`consume_qualifier_after_base`, `consume_post_type_qualifiers`).
        let written_volatile = self.attrs.parsing_volatile() && !self.attrs.volatile_from_stars;
        if self.typedef_base_volatile.contains(name) {
            self.attrs.set_volatile(true);
            self.attrs.volatile_from_stars = false;
        }
        // `atomic_int x;` is `_Atomic int x;`.
        if self.typedef_base_atomic.contains(name) {
            self.attrs.set_atomic(true);
        }
        self.attrs.set_typedef_object_volatile(
            written_volatile || self.typedef_object_volatile.contains(name),
        );
        self.attrs
            .set_typedef_object_atomic(self.typedef_object_atomic.contains(name));
    }

    /// Consume trailing qualifiers and _Complex that may follow a resolved base type.
    /// C allows "int static x;" and "double _Complex".
    /// A `const`, `constexpr`, `volatile` or `restrict` after a base type
    /// specifier. An `auto` before it is a storage class by now, so a
    /// `constexpr` here is the later of the two (GCC 16.2 diagnostic order).
    fn consume_qualifier_after_base(&mut self) {
        match self.peek() {
            TokenKind::Const => self.attrs.set_const(true),
            TokenKind::Volatile => {
                self.attrs.set_volatile(true);
                self.attrs.volatile_from_stars = false;
                // Behind a typedef name it qualifies the named type, as
                // before it (`fn_t volatile f`; see the typedef name's arm
                // of `parse_type_specifier`).
                if self.attrs.parsing_typedef_use() {
                    self.attrs.mark_typedef_object_volatile();
                }
            }
            TokenKind::Restrict => self.attrs.set_restrict(true),
            TokenKind::Constexpr => {
                self.attrs.set_const(true);
                self.attrs.set_constexpr(true);
                if self.attrs.parsing_nested_fn() {
                    self.attrs.mark_constexpr_last();
                }
            }
            _ => {}
        }
        self.advance();
    }

    fn consume_trailing_qualifiers(&mut self, mut base: TypeSpecifier) -> TypeSpecifier {
        loop {
            match self.peek() {
                TokenKind::Complex => {
                    self.advance();
                    base = match base {
                        TypeSpecifier::Float => TypeSpecifier::ComplexFloat,
                        TypeSpecifier::Double => TypeSpecifier::ComplexDouble,
                        TypeSpecifier::LongDouble => TypeSpecifier::ComplexLongDouble,
                        _ => TypeSpecifier::ComplexDouble,
                    };
                }
                // Qualifiers after the base type (`char const c`) are the
                // declaration's, exactly as before it.
                TokenKind::Const
                | TokenKind::Constexpr
                | TokenKind::Volatile
                | TokenKind::Restrict => {
                    self.consume_qualifier_after_base();
                }
                TokenKind::Static => {
                    self.advance();
                    self.attrs.set_static(true);
                }
                TokenKind::Extern => {
                    self.advance();
                    self.attrs.set_extern(true);
                }
                TokenKind::Register => {
                    self.advance();
                }
                // `auto` shares `register`'s token position, and for a variable both are
                // type-irrelevant -- but at block scope on a *function* `auto` is load-bearing:
                // C11 6.7.1p5 makes every block-scope function declaration *without* `auto`
                // denote the externally-visible entity, and GNU C uses `auto` to spell a
                // nested function, i.e. a distinct entity whose prototype must never retype
                // the outer one. Dropping the fact here is what forced sema to guess with type
                // inequality instead (F01), and guessing is how the miscompile survived.
                TokenKind::Auto => {
                    self.advance();
                    self.attrs.set_nested_fn(true);
                }
                TokenKind::ThreadLocal => {
                    self.advance();
                    self.attrs.set_thread_local(true);
                }
                TokenKind::Noreturn => {
                    self.advance();
                    self.attrs.set_noreturn(true);
                }
                TokenKind::Inline => {
                    self.advance();
                    self.attrs.set_inline(true);
                }
                TokenKind::Attribute => {
                    let (_, aligned, _, _, _) = self.parse_gcc_attributes_spec();
                    if let Some(a) = aligned {
                        self.attrs.parsed_alignas =
                            Some(self.attrs.parsed_alignas.map_or(a, |prev| prev.max(a)));
                    }
                }
                TokenKind::Extension => {
                    self.advance();
                }
                TokenKind::SegGs => {
                    self.advance();
                    self.attrs.parsing_address_space = AddressSpace::SegGs;
                }
                TokenKind::SegFs => {
                    self.advance();
                    self.attrs.parsing_address_space = AddressSpace::SegFs;
                }
                _ => break,
            }
        }
        base
    }

    /// Parse struct or union field declarations inside braces.
    pub(super) fn parse_struct_fields(&mut self) -> Vec<StructFieldDecl> {
        let mut fields = Vec::with_capacity(8);
        let mut open = self.peek_span();
        // The members' `volatile` qualifiers must not outlive the body:
        // `struct S { volatile int a; } s;` leaves `s` non-volatile.
        let outer_volatile = self.attrs.parsing_volatile();
        // Likewise `_Atomic`: `struct S { _Atomic int a; } s;` is no atomic `s`.
        let outer_atomic = self.attrs.parsing_atomic();
        let outer_const = self.attrs.parsing_const();
        let outer_pointer_const = self.attrs.parsing_pointer_const();
        let outer_counted_by = self.attrs.parsing_counted_by.take();
        // A record body is a declaration-specifier scope of its own. A
        // `__attribute__((vector_size(N)))` pending for the ENCLOSING
        // declaration must not be consumed by the first member, and one
        // parsed on a member must not leak to the next member or out of
        // the body. `save_flags()` packs booleans only, so the three Options are
        // taken and restored explicitly (the same invariant as a compound
        // statement, proven by vector_attr_scope_tests).
        let outer_vector_size = self.attrs.parsing_vector_size.take();
        let outer_vector_size_expr = self.attrs.parsing_vector_size_expr.take();
        let outer_ext_vector_nelem = self.attrs.parsing_ext_vector_nelem.take();
        // And of its own for calling conventions: the one pending for the
        // declaration the record is the type of is that declaration's.
        let outer_conventions = self.attrs.take_conventions();
        self.expect_context(&TokenKind::LBrace, "for struct/union body");
        // Trampoline levels for member types that are nested record
        // DEFINITIONS (`struct A { struct B { ... } y; }`): the nested body is
        // parsed by THIS loop against an explicit stack instead of the
        // parse_struct_fields -> parse_type_specifier -> parse_struct_or_union
        // recursion, so nesting depth is bounded by heap, not the Rust stack
        // or TYPE_FRAME_BUDGET (limits-structnest.c nests 10,000 deep).
        let mut levels: Vec<RecordLevel> = Vec::new();
        loop {
            // Budget termination guarantee: once the nesting budget is
            // exhausted, every level unwinds immediately instead of
            // grinding through the remaining tokens (the budget
            // diagnostic is the TU verdict).  Merged with the body-end
            // condition: each unwinding level closes its body exactly as
            // the recursive formulation did (one expect_closing per level).
            // A pragma between two members, or after the last, is performed
            // where it stands. The record takes the `#pragma pack` in force
            // at its closing brace (`record_finish`), for all its members,
            // which is GCC's rule: `struct { char c;` / `#pragma pack(push,
            // 1)` / `int i; };` is five bytes. Until here the member loop
            // skipped the marker as an unknown token, so that record was
            // eight bytes -- not GCC's layout -- and a `push` in a body was
            // never seen by the `pop` after it.
            self.take_pragma_markers();
            if self.nesting_budget_diagnosed
                || matches!(self.peek(), TokenKind::RBrace | TokenKind::Eof)
            {
                self.expect_closing(&TokenKind::RBrace, open);
                if let Some(level) = levels.pop() {
                    // The nested definition's body is complete.  Restore the
                    // body-boundary state FIRST (parse_struct_fields' exit
                    // contract), then the parse_struct_or_union const wrap,
                    // then finish the TypeSpecifier (parse_type_specifier's
                    // trailing-qualifier wrap and the declarator resume come
                    // after) -- the exact recursive unwind order, so a
                    // post-body `__attribute__` side effect on any of these
                    // flags survives the hand-back.
                    self.attrs.set_volatile(level.nested_body_outer_volatile);
                    self.attrs.set_atomic(level.nested_body_outer_atomic);
                    self.attrs.set_const(level.nested_body_outer_const);
                    self.attrs
                        .set_pointer_const(level.nested_body_outer_pointer_const);
                    self.attrs.parsing_counted_by = level.nested_body_outer_counted_by;
                    self.attrs.parsing_vector_size = level.nested_body_outer_vector_size;
                    self.attrs.parsing_vector_size_expr = level.nested_body_outer_vector_size_expr;
                    self.attrs.parsing_ext_vector_nelem = level.nested_body_outer_ext_vector_nelem;
                    self.attrs
                        .restore_conventions(level.nested_body_outer_conventions);
                    self.attrs.set_const(level.nested_body_saved_const);
                    let ts = self.record_finish(level.nested_header, Some(fields));
                    let ts = self.consume_trailing_qualifiers(ts);
                    fields = level.parent_fields;
                    open = level.parent_open;
                    self.finish_field_after_type(
                        ts,
                        &mut fields,
                        level.parent_pre_spec_packed,
                        level.parent_pos_before,
                    );
                    continue;
                }
                break;
            }
            let pos_before = self.pos;
            self.attrs.parsing_counted_by = None;
            self.attrs.parsing_vector_size = None;
            self.attrs.parsing_vector_size_expr = None;
            self.attrs.parsing_ext_vector_nelem = None;
            // A member's convention is its own: the one a previous member
            // named and could not use (`int __attribute__((fastcall)) n;`)
            // is not this member's, and `fastcall` there and `regparm` here
            // are not the two on one function that is an error.
            self.attrs.restore_conventions(Default::default());
            let (pre_spec_packed, pre_spec_align, _, _, _) = self.parse_gcc_attributes_spec();
            if let Some(a) = pre_spec_align {
                self.attrs.parsed_alignas =
                    Some(self.attrs.parsed_alignas.map_or(a, |prev| prev.max(a)));
            }
            self.skip_gcc_extensions();
            // Per-field reset: an `address_space(__seg_gs)` attribute parsed
            // for one field must not leak into the next (fields without a
            // declarator — anonymous/bitfield arms — never snapshot it).
            self.attrs.parsing_address_space = AddressSpace::Default;
            // Likewise `volatile`: a previous member's qualifier must not
            // make this member volatile (`volatile int a; int b;`), nor its
            // `_Atomic` this member atomic.
            self.attrs.set_volatile(false);
            self.attrs.set_atomic(false);
            self.attrs.set_const(false);
            self.attrs.set_pointer_const(false);
            if matches!(self.peek(), TokenKind::Semicolon) {
                self.advance();
                continue;
            }
            // C11 6.7.2.1: _Static_assert is allowed as a struct-declaration.
            // Struct members carry no AST slot for assertions, so the
            // assertion is queued and emitted after the enclosing item, where
            // sema decides it like any other.
            if matches!(self.peek(), TokenKind::StaticAssert) {
                let deferred = self.parse_static_assert();
                // Speculative parses (nested-function and cast lookahead)
                // can parse one member list twice inside an item; the
                // queue drains only between items, so the span identifies
                // a re-parse exactly.
                if !self
                    .deferred_static_asserts
                    .iter()
                    .any(|queued| queued.span == deferred.span)
                {
                    self.deferred_static_asserts.push(deferred);
                }
                continue;
            }
            if self.at_struct_or_union_def() {
                // The member's type is a nested record DEFINITION: parse its
                // header here and push this body level, then let the loop
                // parse the nested body -- no Rust recursion.
                let nested_header = self.record_field_type_header();
                let level = RecordLevel {
                    nested_header,
                    nested_body_saved_const: self.attrs.parsing_const(),
                    nested_body_outer_volatile: self.attrs.parsing_volatile(),
                    nested_body_outer_atomic: self.attrs.parsing_atomic(),
                    nested_body_outer_const: self.attrs.parsing_const(),
                    nested_body_outer_pointer_const: self.attrs.parsing_pointer_const(),
                    nested_body_outer_counted_by: self.attrs.parsing_counted_by.take(),
                    nested_body_outer_vector_size: self.attrs.parsing_vector_size.take(),
                    nested_body_outer_vector_size_expr: self.attrs.parsing_vector_size_expr.take(),
                    nested_body_outer_ext_vector_nelem: self.attrs.parsing_ext_vector_nelem.take(),
                    nested_body_outer_conventions: self.attrs.take_conventions(),
                    parent_fields: std::mem::take(&mut fields),
                    parent_open: open,
                    parent_pos_before: pos_before,
                    parent_pre_spec_packed: pre_spec_packed,
                };
                levels.push(level);
                fields = Vec::with_capacity(8);
                open = self.peek_span();
                self.expect_context(&TokenKind::LBrace, "for struct/union body");
                continue;
            }
            if let Some(type_spec) = self.parse_type_specifier() {
                self.finish_field_after_type(type_spec, &mut fields, pre_spec_packed, pos_before);
            } else {
                self.advance(); // skip unknown
            }
            // Universal progress guarantee: a field parse that consumed
            // nothing (e.g. a budget-exhausted placeholder type) must not
            // be retried on the same token.
            if self.pos == pos_before {
                self.advance();
            }
        }
        self.attrs.set_volatile(outer_volatile);
        self.attrs.set_atomic(outer_atomic);
        self.attrs.set_const(outer_const);
        self.attrs.set_pointer_const(outer_pointer_const);
        self.attrs.parsing_counted_by = outer_counted_by;
        self.attrs.parsing_vector_size = outer_vector_size;
        self.attrs.parsing_vector_size_expr = outer_vector_size_expr;
        self.attrs.parsing_ext_vector_nelem = outer_ext_vector_nelem;
        self.attrs.restore_conventions(outer_conventions);
        fields
    }

    /// True when the tokens at the member type position form a bare
    /// `struct`/`union` DEFINITION (optionally preceded by type qualifiers):
    /// `struct [attrs] [tag] [attrs] { ... }`.  Only these take the iterative
    /// record trampoline; tag references (`struct S *p;`) and anything else
    /// parse through `parse_type_specifier` as before.
    fn at_struct_or_union_def(&self) -> bool {
        let mut i = self.pos;
        // Leading type qualifiers (`const struct { ... }`) are consumed by
        // record_field_type_header with the parse_type_specifier arm's exact
        // attribute effects.
        while let Some(t) = self.tokens.get(i).map(|t| &t.kind) {
            match t {
                TokenKind::Const | TokenKind::Volatile | TokenKind::Restrict => i += 1,
                _ => break,
            }
        }
        match self.tokens.get(i).map(|t| &t.kind) {
            Some(TokenKind::Struct) | Some(TokenKind::Union) => i += 1,
            _ => return false,
        }
        // `struct [attrs] [tag] [attrs] {`: scan (bounded) for the body
        // brace; any declarator-side token means a tag reference.  Tokens
        // INSIDE attribute parentheses/brackets are skipped wholesale (an
        // attribute argument may be any token: `aligned(8)`, `mode(SI)`,
        // string arguments), and the scan aborts on an unbalanced close so a
        // malformed group can never mis-route the trampoline.
        let mut depth = 0i32;
        for _ in 0..64 {
            match self.tokens.get(i).map(|t| &t.kind) {
                Some(TokenKind::LBrace) if depth == 0 => return true,
                Some(TokenKind::LParen) | Some(TokenKind::LBracket) => {
                    depth += 1;
                    i += 1;
                }
                Some(TokenKind::RParen) | Some(TokenKind::RBracket) => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                    i += 1;
                }
                Some(_) if depth > 0 => i += 1,
                Some(TokenKind::Attribute) | Some(TokenKind::Identifier(_)) => i += 1,
                _ => return false,
            }
        }
        false
    }

    /// The nested-definition path of a member type: the exact
    /// `parse_type_specifier` flow for a type starting with a bare (or
    /// qualifier-led) `struct`/`union` DEFINITION, through the record header
    /// and up to the body.  Used by the parse_struct_fields trampoline
    /// instead of the recursive parse_type_specifier -> parse_struct_or_union
    /// chain; the resume path completes parse_type_specifier's tail
    /// (`consume_trailing_qualifiers`).
    fn record_field_type_header(&mut self) -> RecordHeader {
        self.attrs.spec_type_unused = false;
        self.skip_gcc_extensions();
        loop {
            match self.peek() {
                TokenKind::Const => {
                    self.advance();
                    self.attrs.set_const(true);
                }
                TokenKind::Volatile => {
                    self.advance();
                    self.attrs.set_volatile(true);
                    self.attrs.volatile_from_stars = false;
                }
                TokenKind::Restrict => {
                    self.advance();
                    self.attrs.set_restrict(true);
                }
                _ => break,
            }
        }
        let is_struct = matches!(self.peek(), TokenKind::Struct);
        self.advance(); // the `struct` / `union` keyword (collecting-loop arm)
        self.record_header(is_struct)
    }

    /// The remainder of one member's parse after its type specifier is
    /// complete: the vector-size wrap, anonymous-member handling, declarators
    /// (which own the type), and the trailing semicolon contract.  Shared by
    /// the ordinary type path and the record trampoline's resume (a nested
    /// definition's `} y;` field).
    fn finish_field_after_type(
        &mut self,
        type_spec: TypeSpecifier,
        fields: &mut Vec<StructFieldDecl>,
        pre_spec_packed: bool,
        pos_before: usize,
    ) {
        // `vector_size(N)` / `ext_vector_type(N)` is a SPECIFIER
        // attribute. Unlike a variable Declaration, StructFieldDecl
        // has no size slot, so wrap the member's BASE spec here,
        // before `fold_simple_derived` adds pointer/array layers.
        // A deferred vector_size(EXPR) is carried on the field for
        // sema (it needs the layout engine for `sizeof(struct T)`).
        let field_vector_size_expr = self.attrs.parsing_vector_size_expr.take();
        let type_spec = self.apply_pending_vector_attr(type_spec);
        if matches!(self.peek(), TokenKind::Semicolon) {
            // A tag reference without a declarator is not an anonymous
            // member (C11 6.7.2.1p13). Treating `struct S;` inside S
            // as a member constructs a cyclic layout and makes member
            // lookup recurse forever. The tag reference has no body
            // to register; retain the warning, not a synthetic field.
            if matches!(
                &type_spec,
                TypeSpecifier::Struct(Some(_), None, ..) | TypeSpecifier::Union(Some(_), None, ..)
            ) {
                self.diagnostics
                    .warning("declaration does not declare anything", self.peek_span());
                return;
            }
            // Anonymous field (e.g., anonymous struct/union)
            self.check_field_designated_attribute(&type_spec, self.peek_span());
            let alignment = self.attrs.parsed_alignas.take();
            let alignas_type = self.attrs.parsed_alignas_type.take();
            fields.push(StructFieldDecl {
                use_attrs: Default::default(),
                span: self.peek_span(),
                type_spec,
                name: None,
                bit_width: None,
                derived: Vec::new(),
                alignment,
                alignas_type,
                is_packed: pre_spec_packed,
                base_volatile: false,
                base_atomic: false,
                base_restrict: false,
                base_const: self.attrs.parsing_const(),
                object_volatile: false,
                object_const: self.attrs.parsing_const(),
                counted_by: None,
                vector_size_expr: field_vector_size_expr.clone(),
            });
        } else {
            self.parse_struct_field_declarators(
                type_spec,
                fields,
                pre_spec_packed,
                &field_vector_size_expr,
            );
        }
        self.skip_gcc_extensions();
        if matches!(self.peek(), TokenKind::Semicolon) {
            self.advance();
        } else if matches!(self.peek(), TokenKind::RBrace) {
            // gcc 16.2 (default gnu23, no -fpermissive needed):
            // `struct S { int x };` is a PEDWARN, not a hard error --
            // "no semicolon at end of struct or union".  This is the
            // last field of `struct S0` in gcc.c-torture/compile/
            // pr72802.c (`signed f5` followed directly by `};`).
            self.diagnostics.warning(
                "no semicolon at end of struct or union".to_owned(),
                self.peek_span(),
            );
        } else {
            self.expect_after(&TokenKind::Semicolon, "after struct field declaration");
        }
        // Universal progress guarantee: a field parse that consumed
        // nothing (e.g. a budget-exhausted placeholder type) must not
        // be retried on the same token.
        if self.pos == pos_before {
            self.advance();
        }
    }

    /// Reject a named address space on a struct or union field object, as GCC
    /// 14 does (`'__seg_gs' specified for structure field 'f'`). Such a field
    /// would need per-object storage that a record cannot give it, so lccc
    /// used to drop the qualifier silently and the field read generic memory.
    ///
    /// A qualifier is legal only where it reaches the field through an
    /// indirection: `int __seg_gs *p`, `int __seg_gs *arr[4]`,
    /// `int __seg_gs (*fp)(void)` qualify the pointee or the return type, not
    /// the field object. `int __seg_gs f`, `int __seg_gs a[4]`, and a bit-field
    /// all qualify the field object itself. A qualifier written after the
    /// declarator's last `*` (`int *__seg_gs p`) names the pointer object and
    /// is always rejected.
    fn check_struct_field_space(
        &mut self,
        base_space: AddressSpace,
        object_space: AddressSpace,
        name: Option<&str>,
        derived: &[DerivedDeclarator],
        field_type: &TypeSpecifier,
        span: Span,
    ) {
        let has_indirection = matches!(
            field_type,
            TypeSpecifier::Pointer(..) | TypeSpecifier::FunctionPointer(..)
        ) || derived.iter().any(|d| {
            matches!(
                d,
                DerivedDeclarator::Pointer(..)
                    | DerivedDeclarator::Function(..)
                    | DerivedDeclarator::FunctionPointer(..)
            )
        });
        let offending = if object_space != AddressSpace::Default {
            object_space
        } else if base_space != AddressSpace::Default && !has_indirection {
            base_space
        } else {
            return;
        };
        let message = match name {
            Some(n) => format!("'{}' specified for structure field '{}'", offending, n),
            None => format!("'{}' specified for structure field", offending),
        };
        self.emit_error(message, span);
    }

    /// Pending attributes on a member declaration must not become attributes
    /// of its enclosing record. Record definitions consumed their own bit.
    fn check_field_designated_attribute(&mut self, spec: &TypeSpecifier, span: Span) {
        if !self.attrs.parsing_designated_init() {
            return;
        }
        self.attrs.set_designated_init(false);
        let mut resolved = spec;
        for _ in 0..32 {
            let TypeSpecifier::TypedefName(name) = resolved else {
                break;
            };
            let Some(next) = self.typedef_type_specs.get(name) else {
                return;
            };
            resolved = next;
        }
        if matches!(resolved, TypeSpecifier::Struct(..)) {
            self.diagnostics.warning_with_kind(
                "ignoring attributes applied to struct after definition".to_string(),
                span,
                crate::common::error::WarningKind::Attributes,
            );
        } else {
            self.emit_error(
                "'designated_init' attribute is only valid on 'struct' type",
                span,
            );
        }
    }

    /// Parse one or more declarators for a struct field using the general
    /// declarator parser. This correctly handles complex declarators like
    /// function pointers returning function pointers (e.g.,
    /// `void (*(*xDlSym)(sqlite3_vfs*, void*, const char *))(void)`).
    fn parse_struct_field_declarators(
        &mut self,
        type_spec: TypeSpecifier,
        fields: &mut Vec<StructFieldDecl>,
        pre_spec_packed: bool,
        vector_size_expr: &Option<Box<Expr>>,
    ) {
        // Owned base type: moved into the first field that consumes it and
        // cloned ONLY when a comma actually introduces a second declarator
        // (`struct { T x, y; }`).  With the previous always-clone contract a
        // deep nested-record base made every level of
        // `struct { struct { ... } x; }` cost O(depth) to copy -- quadratic in
        // the nesting depth (limits-structnest.c).
        let mut type_spec = Some(type_spec);
        let mut type_spec_clone_source: Option<TypeSpecifier> = None;
        let field_spec_const = self.attrs.parsing_const();
        // Capture _Alignas value that was parsed during type specifier parsing
        let mut alignas_from_type = self.attrs.parsed_alignas.take();
        let mut packed_from_type = pre_spec_packed;

        // Consume post-type qualifiers that may appear between type and declarator
        // in struct field declarations: e.g., "char _Alignas(32) c;"
        self.consume_struct_field_qualifiers(&mut alignas_from_type, &mut packed_from_type);
        // A type-form `_Alignas` the parser could not size (in either
        // position) is resolved by the layout builders.
        let alignas_type = self.attrs.parsed_alignas_type.take();

        // Snapshot the field's address-space qualifier NOW (before the
        // declarator parser runs — the abstract-declarator path consumes and
        // clears `parsing_address_space`, so reading it afterwards loses the
        // qualifier). The kernel's percpu fields depend on this:
        // `unsigned int __percpu *read_count;` must type the field as a
        // %gs-qualified pointer, otherwise assigning `alloc_percpu(int)`
        // (a `__seg_gs int *`) trips "incompatible pointer types".
        let field_addr_space = self.attrs.parsing_address_space;
        self.attrs.parsing_address_space = AddressSpace::Default;
        // `volatile` written in the specifier applies to every declarator. A
        // star's `volatile` in an earlier declarator (`volatile int *a, b;`
        // style) must not leak into the next one, so each declarator restarts
        // from the specifier's flag.
        let spec_volatile = self.attrs.parsing_volatile();
        let spec_use_attrs = std::mem::take(&mut self.attrs.use_attrs);

        loop {
            self.attrs.use_attrs = spec_use_attrs.clone();
            self.attrs.set_volatile(spec_volatile);
            // Handle unnamed bitfield: `: constant-expr`
            if matches!(self.peek(), TokenKind::Colon) {
                self.advance();
                // Use parse_assignment_expr to avoid consuming comma as comma-operator.
                // Bitfield width is a constant expression (no comma operator at top level).
                let bit_width = Some(Box::new(self.parse_assignment_expr()));
                let (extra_packed, extra_aligned, _, _, _) = self.parse_gcc_attributes();
                let alignment = [extra_aligned, alignas_from_type]
                    .into_iter()
                    .flatten()
                    .max();
                let colon_span = self.peek_span();
                self.check_struct_field_space(
                    field_addr_space,
                    AddressSpace::Default,
                    None,
                    &[],
                    &TypeSpecifier::Void,
                    colon_span,
                );
                if matches!(self.peek(), TokenKind::Comma) && type_spec_clone_source.is_none() {
                    type_spec_clone_source = type_spec.clone();
                }
                let base = type_spec.take().unwrap_or_else(|| {
                    type_spec_clone_source.as_ref().cloned().unwrap_or_else(|| {
                        // Invariant: every repeated bitfield declarator
                        // follows a comma that saved the base type.  If that
                        // ever regresses, fail soft with a diagnostic and a
                        // placeholder base instead of an ICE: a parser bug
                        // must not crash the compiler on hostile input.
                        self.diagnostics
                            .error("missing type specifier for bitfield declarator", colon_span);
                        TypeSpecifier::Void
                    })
                });
                fields.push(StructFieldDecl {
                    use_attrs: std::mem::take(&mut self.attrs.use_attrs),
                    span: colon_span,
                    type_spec: base,
                    name: None,
                    bit_width,
                    derived: Vec::new(),
                    alignment,
                    alignas_type: alignas_type.clone(),
                    is_packed: packed_from_type || extra_packed,
                    base_volatile: false,
                    base_atomic: false,
                    base_restrict: false,
                    base_const: false,
                    object_volatile: false,
                    object_const: false,
                    counted_by: None,
                    vector_size_expr: vector_size_expr.clone(),
                });
                if !self.consume_if(&TokenKind::Comma) {
                    break;
                }
                continue;
            }

            // Use the general-purpose declarator parser. This handles all cases:
            // simple pointers, arrays, function pointers, and nested function
            // pointer declarators of arbitrary depth.
            // parse_declarator_with_attrs also consumes trailing __attribute__ and
            // returns the aligned value from __attribute__((aligned(N))).
            let declarator_span = self.peek_span();
            let pre_decl_counted_by = self.attrs.parsing_counted_by.take();
            self.attrs.declarator_object_space = AddressSpace::Default;
            let (name, derived, _, _, decl_aligned, decl_packed) =
                self.parse_declarator_with_attrs();
            // C11 6.7.2.1p2: a member shall not have function type. GCC 16.2
            // and Clang 23.1.4 reject `struct S { int m(int); };` and the K&R
            // `int (*const (m)(int));` with "field 'm' declared as a
            // function". A function-POINTER field ends in FunctionPointer
            // (the parenthesised star keeps its Pointer marker), so the
            // `derived.last()` test leaves `int (*m)(int)` legal.
            if matches!(derived.last(), Some(DerivedDeclarator::Function(..))) {
                self.emit_error(
                    format!(
                        "field '{}' declared as a function",
                        name.as_deref().unwrap_or("")
                    ),
                    declarator_span,
                );
            }
            // The declarator's volatile qualifiers (see `declarator_base_volatile`).
            let decl_base_volatile = self.attrs.declarator_base_volatile;
            let decl_base_atomic = self.attrs.declarator_base_atomic;
            let decl_base_restrict = self.attrs.declarator_base_restrict;
            let decl_object_volatile = self.attrs.declarator_object_volatile;
            let field_base_const = field_spec_const;
            let field_object_const = if derived
                .iter()
                .any(|d| matches!(d, DerivedDeclarator::Pointer(..)))
            {
                self.attrs.parsing_pointer_const()
            } else {
                field_spec_const
            };
            let declarator_object_space = std::mem::replace(
                &mut self.attrs.declarator_object_space,
                AddressSpace::Default,
            );

            // Parse optional bitfield width (constant-expression, not full expr with comma)
            let bit_width = if self.consume_if(&TokenKind::Colon) {
                Some(Box::new(self.parse_assignment_expr()))
            } else {
                None
            };

            // Parse any additional trailing GCC __attribute__ (e.g., after bitfield width)
            let (extra_packed, extra_aligned, _, _, _) = self.parse_gcc_attributes();
            let counted_by = self.attrs.parsing_counted_by.take().or(pre_decl_counted_by);
            let decl_vector_size_expr = self
                .attrs
                .parsing_vector_size_expr
                .take()
                .or_else(|| vector_size_expr.clone());

            // The strictest of every alignment source applies (C11 6.7.5p6;
            // GCC's `aligned` attribute on a member only ever raises it).
            let alignment = [decl_aligned, extra_aligned, alignas_from_type]
                .into_iter()
                .flatten()
                .max();
            let is_packed = packed_from_type || decl_packed || extra_packed;

            // For backward compatibility with downstream code that reads type_spec
            // directly, fold simple derived declarators (pointers, arrays) into
            // type_spec. Only use the derived field for complex cases with function
            // pointers that require build_full_ctype().
            if matches!(self.peek(), TokenKind::Comma) && type_spec_clone_source.is_none() {
                type_spec_clone_source = type_spec.clone();
            }
            let base = type_spec.take().unwrap_or_else(|| {
                type_spec_clone_source.as_ref().cloned().unwrap_or_else(|| {
                    // Same soft-fail contract as the bitfield arm above: a
                    // repeated declarator without a saved base is a parser
                    // invariant break, not an ICE.
                    self.diagnostics
                        .error("missing type specifier for declarator", declarator_span);
                    TypeSpecifier::Void
                })
            });
            let base = self.apply_pending_vector_attr(base);
            let (mut field_type, field_derived) = Self::fold_simple_derived(base, &derived);
            self.check_field_designated_attribute(&field_type, declarator_span);
            self.check_struct_field_space(
                field_addr_space,
                declarator_object_space,
                name.as_deref(),
                &derived,
                &field_type,
                declarator_span,
            );
            // Attach the address-space qualifier (e.g. `__percpu`) to the
            // pointer the qualifier was written BEFORE. GCC binds such a
            // qualifier to the first (innermost) star: `unsigned int __percpu
            // *read_count` dereferences with %gs, `int __seg_gs **f` keeps
            // the outer dereference generic and puts %gs on the second
            // (`**f`), and `void __percpu *pptrs[]` (DECLARE_FLEX_ARRAY)
            // makes every ELEMENT a %gs-qualified pointer, so the slot sits
            // under the array dimensions.
            if field_addr_space != AddressSpace::Default {
                field_type = Self::attach_before_star_space(field_type, field_addr_space);
            }

            fields.push(StructFieldDecl {
                use_attrs: std::mem::take(&mut self.attrs.use_attrs),
                span: declarator_span,
                type_spec: field_type,
                name,
                bit_width,
                derived: field_derived,
                alignment,
                alignas_type: alignas_type.clone(),
                is_packed,
                base_volatile: decl_base_volatile,
                base_atomic: decl_base_atomic,
                base_restrict: decl_base_restrict,
                base_const: field_base_const,
                object_volatile: decl_object_volatile,
                object_const: field_object_const,
                counted_by,
                vector_size_expr: decl_vector_size_expr,
            });

            if !self.consume_if(&TokenKind::Comma) {
                break;
            }
        }
    }

    /// Consume qualifiers that may appear between type specifier and declarator
    /// in struct field declarations. Handles _Alignas, const, volatile, etc.
    fn consume_struct_field_qualifiers(
        &mut self,
        alignas: &mut Option<usize>,
        is_packed: &mut bool,
    ) {
        loop {
            match self.peek() {
                TokenKind::Const
                | TokenKind::Constexpr
                | TokenKind::Volatile
                | TokenKind::Restrict => {
                    self.advance();
                }
                TokenKind::SegGs => {
                    self.advance();
                    self.attrs.parsing_address_space = AddressSpace::SegGs;
                }
                TokenKind::SegFs => {
                    self.advance();
                    self.attrs.parsing_address_space = AddressSpace::SegFs;
                }
                TokenKind::Alignas => {
                    self.advance();
                    if let Some(align) = self.parse_alignas_argument() {
                        *alignas = Some(alignas.map_or(align, |prev| prev.max(align)));
                    }
                }
                TokenKind::Attribute => {
                    let (attr_packed, attr_aligned, _, _, _) = self.parse_gcc_attributes();
                    *is_packed = *is_packed || attr_packed;
                    if let Some(a) = attr_aligned {
                        *alignas = Some(alignas.map_or(a, |prev| prev.max(a)));
                    }
                }
                TokenKind::Extension => {
                    self.advance();
                }
                _ => break,
            }
        }
    }

    /// For simple derived declarators (just pointers and/or arrays), fold them
    /// into the TypeSpecifier directly to maintain backward compatibility with
    /// downstream code. For complex cases (function pointers), return the
    /// derived list for downstream to process with build_full_ctype().
    /// Bind a BEFORE-the-star address-space qualifier to the pointer it
    /// applies to. GCC attaches such a qualifier to the first (innermost)
    /// star, reached through any array dimensions and outer pointer levels:
    /// `unsigned int __percpu *read_count` dereferences with %gs, `int
    /// __seg_gs **f` keeps the outer dereference generic and puts %gs on the
    /// second (`**f`), and `void __percpu *pptrs[]` (DECLARE_FLEX_ARRAY)
    /// makes every ELEMENT a %gs-qualified pointer, so the slot sits under
    /// the array dimensions. A type without a bindable pointer is returned
    /// unchanged (the qualifier was rejected by check_struct_field_space).
    fn attach_before_star_space(t: TypeSpecifier, space: AddressSpace) -> TypeSpecifier {
        match t {
            TypeSpecifier::Array(elem, n) => {
                TypeSpecifier::Array(Box::new(Self::attach_before_star_space(*elem, space)), n)
            }
            TypeSpecifier::Pointer(pointee, s)
                if matches!(&*pointee, TypeSpecifier::Pointer(..)) =>
            {
                TypeSpecifier::Pointer(Box::new(Self::attach_before_star_space(*pointee, space)), s)
            }
            TypeSpecifier::Pointer(pointee, _) => TypeSpecifier::Pointer(pointee, space),
            other => other,
        }
    }

    fn fold_simple_derived(
        base: TypeSpecifier,
        derived: &[DerivedDeclarator],
    ) -> (TypeSpecifier, Vec<DerivedDeclarator>) {
        // If derived contains any function-related declarators, pass it through
        let has_function = derived.iter().any(|d| {
            matches!(
                d,
                DerivedDeclarator::Function(..) | DerivedDeclarator::FunctionPointer(..)
            )
        });

        // A star's own CVR run has no representation in `TypeSpecifier::Pointer`
        // (which carries only the space), so folding would silently drop a
        // middle level's `const` (`int *const *p`) and accept `*p = 0`.
        // Keep the declarator list, which carries it, for the general builder.
        let has_star_qualifiers = derived
            .iter()
            .any(|d| matches!(d, DerivedDeclarator::Pointer(_, cvr) if *cvr != 0));

        if has_function || has_star_qualifiers {
            return (base, derived.to_vec());
        }

        if derived.is_empty() {
            return (base, Vec::new());
        }

        // Simple case: only Pointer and Array declarators. Fold into type_spec.
        // The space mapping replicates `build_full_ctype_with_base` exactly
        // (its `pointee_space_before`): the wrapper built at step i takes the
        // space stored at derived[i-1] — the qualifier written after star j
        // says the pointer values that the next-outer star points at live in
        // that space (`struct sd * __seg_gs *sd` = the kernel's
        // `struct sched_domain * __percpu *`: the first dereference reads %gs).
        // The old code dropped every space, so field types lost %gs and
        // `free_percpu(sdd->sd)` failed that GCC accepts.
        //
        // The base is MOVED into the wrapper chain, not cloned: a deep
        // nested-record type (gcc.c-torture limits-structnest.c's 10k
        // `struct { struct { ... } }` levels) is O(depth) to clone, and one
        // clone per member made parsing quadratic (measured n^1.8+). The
        // caller clones only when a comma actually forces a second declarator.
        let mut result = base;
        let mut pending_space = AddressSpace::Default;
        let mut i = 0;
        while i < derived.len() {
            match &derived[i] {
                DerivedDeclarator::Pointer(space, _) => {
                    result = TypeSpecifier::Pointer(Box::new(result), pending_space);
                    pending_space = *space;
                    i += 1;
                }
                DerivedDeclarator::Array(_) => {
                    // Collect consecutive array dims, apply in reverse (innermost first)
                    let start = i;
                    while i < derived.len() && matches!(&derived[i], DerivedDeclarator::Array(_)) {
                        i += 1;
                    }
                    for j in (start..i).rev() {
                        if let DerivedDeclarator::Array(size_expr) = &derived[j] {
                            result = TypeSpecifier::Array(Box::new(result), size_expr.clone());
                        }
                    }
                }
                _ => {
                    i += 1;
                }
            }
        }
        (result, Vec::new())
    }

    /// Parse enum variant declarations inside braces.
    pub(super) fn parse_enum_variants(&mut self) -> Vec<EnumVariant> {
        let mut variants = Vec::with_capacity(8);
        let mut next_value: Option<i64> = Some(0);
        let open = self.peek_span();
        self.expect_context(&TokenKind::LBrace, "for enum body");
        while !matches!(self.peek(), TokenKind::RBrace | TokenKind::Eof) {
            if let TokenKind::Identifier(name) = self.peek() {
                let name = name.clone();
                let span = self.peek_span();
                self.advance();
                // Enumerator attributes belong to this enumerator, not the
                // enclosing declaration. Consume them before looking for `=`;
                // otherwise their identifiers (and the initializer's name)
                // become bogus enumerators and overwrite earlier constants.
                let enclosing_attrs = std::mem::take(&mut self.attrs);
                loop {
                    let before = self.pos;
                    self.parse_gcc_attributes();
                    self.skip_c23_attribute_lists();
                    if self.pos == before {
                        break;
                    }
                }
                let maybe_unused = self.attrs.parsing_maybe_unused();
                self.attrs = enclosing_attrs;
                let value = if self.consume_if(&TokenKind::Assign) {
                    Some(Box::new(self.parse_assignment_expr()))
                } else {
                    None
                };
                let variant = EnumVariant {
                    name,
                    value,
                    span,
                    maybe_unused,
                };
                // C11 6.2.1p7: an enumerator's scope begins immediately after
                // its defining enumerator (including its optional `= expr`).
                // Registering incrementally ensures `enum { T = sizeof(T), U = (T) + 10 }`
                // resolves `sizeof(T)` against the outer scope while `(T) + 10`
                // sees the new enumerator rather than an outer typedef or enum.
                self.register_single_enum_constant(&variant, &mut next_value);
                variants.push(variant);
                self.consume_if(&TokenKind::Comma);
            } else {
                self.advance();
            }
        }
        self.expect_closing(&TokenKind::RBrace, open);
        variants
    }

    fn register_single_enum_constant(
        &mut self,
        variant: &super::ast::EnumVariant,
        next_value: &mut Option<i64>,
    ) {
        self.register_single_enum_constant_scoped(variant, next_value, false);
    }

    fn register_single_enum_constant_scoped(
        &mut self,
        variant: &super::ast::EnumVariant,
        next_value: &mut Option<i64>,
        force_scope: bool,
    ) {
        let evaluated = if let Some(ref expr) = variant.value {
            let tag_aligns = if self.struct_tag_alignments.is_empty() {
                None
            } else {
                Some(&self.struct_tag_alignments)
            };
            Self::eval_const_int_expr_with_enums(expr, Some(&self.enum_constants), tag_aligns)
        } else {
            *next_value
        };
        if force_scope || self.block_depth > 0 || self.param_list_depth > 0 {
            self.hide_enum_constant(&variant.name);
            if self.typedefs.contains(&variant.name)
                && !self.shadowed_typedefs.contains(&variant.name)
            {
                self.shadowed_typedefs.insert(variant.name.clone());
            }
        }
        if let Some(val) = evaluated {
            self.enum_constants.insert(variant.name.clone(), val);
            *next_value = val.checked_add(1);
        } else {
            // Value not evaluable at parse time (e.g., sizeof(struct)).
            // Don't store in the value map, but record the name so that
            // expr_has_non_const_identifier knows this is a constant (not a variable).
            self.unevaluable_enum_constants.insert(variant.name.clone());
            *next_value = None;
        }
    }

    fn register_inline_enum_from_spec_scoped(
        &mut self,
        ts: &TypeSpecifier,
        shadowed_added: &mut Vec<String>,
    ) {
        match ts {
            TypeSpecifier::Enum(_, Some(variants), ..) => {
                let mut next_value: Option<i64> = Some(0);
                for variant in variants {
                    if self.typedefs.contains(&variant.name)
                        && !self.shadowed_typedefs.contains(&variant.name)
                    {
                        shadowed_added.push(variant.name.clone());
                    }
                    self.register_single_enum_constant_scoped(variant, &mut next_value, true);
                }
            }
            TypeSpecifier::Pointer(inner, _)
            | TypeSpecifier::Array(inner, _)
            | TypeSpecifier::Vector(inner, _)
            | TypeSpecifier::TypeofType(inner, _)
            | TypeSpecifier::FunctionPointer(inner, ..)
            | TypeSpecifier::BareFunction(inner, ..) => {
                self.register_inline_enum_from_spec_scoped(inner, shadowed_added);
            }
            TypeSpecifier::Struct(_, Some(fields), ..)
            | TypeSpecifier::Union(_, Some(fields), ..) => {
                for f in fields {
                    self.register_inline_enum_from_spec_scoped(&f.type_spec, shadowed_added);
                }
            }
            _ => {}
        }
    }

    /// Enter function-definition parameter scope: re-expose any inline enum
    /// constants declared in `params` before hiding parameter names themselves,
    /// recording both in `enum_scope_log` and `shadowed_added` so leaving the
    /// body restores the enclosing file/block scope cleanly.
    pub(super) fn enter_function_param_scope(
        &mut self,
        params: &[super::ast::ParamDecl],
    ) -> (usize, Vec<String>) {
        let enum_mark = self.enum_scope_log.len();
        let mut shadowed_added = Vec::new();
        for param in params {
            self.register_inline_enum_from_spec_scoped(&param.type_spec, &mut shadowed_added);
        }
        for param in params {
            if let Some(ref pname) = param.name {
                if self.is_parser_enum_constant(pname) {
                    self.hide_enum_constant(pname);
                }
                if self.typedefs.contains(pname) && !self.shadowed_typedefs.contains(pname) {
                    self.shadowed_typedefs.insert(pname.clone());
                    shadowed_added.push(pname.clone());
                }
            }
        }
        (enum_mark, shadowed_added)
    }

    pub(super) fn leave_function_param_scope(
        &mut self,
        enum_mark: usize,
        shadowed_added: Vec<String>,
    ) {
        for n in shadowed_added {
            self.shadowed_typedefs.remove(&n);
        }
        self.restore_enum_scope(enum_mark);
    }

    /// Register enum constant values from parsed variants into the parser's
    /// enum_constants map. This allows later constant expressions (e.g., in
    /// __attribute__((aligned(1 << ENUM_CONST)))) to resolve these identifiers.
    #[allow(dead_code)]
    pub(super) fn register_enum_constants(&mut self, variants: &[super::ast::EnumVariant]) {
        let mut next_value: Option<i64> = Some(0);
        for variant in variants {
            self.register_single_enum_constant(variant, &mut next_value);
        }
    }

    /// Parse a type-name for __builtin_va_arg: type-specifier + abstract declarator.
    pub(super) fn parse_va_arg_type(&mut self) -> TypeSpecifier {
        if let Some(type_spec) = self.parse_type_specifier() {
            let mut result_type = type_spec;
            // Parse pointer declarators. Bounded: see POINTER_DEPTH_BUDGET.
            // These loops build the nested TypeSpecifier directly, so unlike
            // the declarator loops there is no DerivedDeclarator count to
            // cap later -- the depth has to be refused here.
            let mut ptr_depth = 0u32;
            loop {
                let star_span = self.peek_span();
                if !self.consume_if(&TokenKind::Star) {
                    break;
                }
                ptr_depth += 1;
                if !self.enter_pointer_level(ptr_depth, star_span) {
                    break;
                }
                result_type = TypeSpecifier::Pointer(Box::new(result_type), AddressSpace::Default);
                self.skip_cv_qualifiers();
            }
            // Handle function pointer: type (*)(args)
            if matches!(self.peek(), TokenKind::LParen) {
                let save2 = self.pos;
                self.advance();
                if self.consume_if(&TokenKind::Star) {
                    while !matches!(self.peek(), TokenKind::RParen | TokenKind::Eof) {
                        self.advance();
                    }
                    self.consume_if(&TokenKind::RParen);
                    if matches!(self.peek(), TokenKind::LParen) {
                        self.skip_balanced_parens();
                    }
                    result_type =
                        TypeSpecifier::Pointer(Box::new(result_type), AddressSpace::Default);
                } else {
                    self.pos = save2;
                }
            }
            // Parse array dimensions
            while matches!(self.peek(), TokenKind::LBracket) {
                let open = self.peek_span();
                self.advance();
                let size = if matches!(self.peek(), TokenKind::RBracket) {
                    None
                } else {
                    Some(Box::new(self.parse_expr()))
                };
                self.expect_closing(&TokenKind::RBracket, open);
                result_type = TypeSpecifier::Array(Box::new(result_type), size);
            }
            result_type
        } else {
            let span = self.peek_span();
            self.emit_error("expected type in __builtin_va_arg", span);
            TypeSpecifier::Int
        }
    }

    /// Parse a type-name for __builtin_types_compatible_p while retaining the
    /// qualifier level that CType deliberately erases. The returned vector is
    /// ordered base/innermost -> outermost; callers ignore its last element
    /// (top-level CVR qualifiers do not affect type compatibility).
    pub(super) fn parse_compatible_type(&mut self) -> (TypeSpecifier, Vec<u8>) {
        let saved_attrs = self.attrs.clone();
        self.attrs.set_const(false);
        self.attrs.set_volatile(false);
        self.attrs.parsing_address_space = AddressSpace::Default;
        // No enclosing declaration's calling convention is this type's.
        self.attrs.restore_conventions(Default::default());

        let Some(type_spec) = self.parse_type_specifier() else {
            let span = self.peek_span();
            self.emit_error("expected type in __builtin_types_compatible_p", span);
            self.attrs = saved_attrs;
            return (TypeSpecifier::Int, vec![0]);
        };

        // Capture trailing CVR and address-space qualifiers written after the
        // base specifier (`typeof(x) const *`, `int __seg_gs (*)[4]`).
        let q_start = self.pos;
        self.skip_cv_qualifiers();
        let restrict_bit = u8::from(
            self.tokens[q_start..self.pos]
                .iter()
                .any(|tok| matches!(tok.kind, TokenKind::Restrict)),
        ) << 2;
        let base_quals = u8::from(self.attrs.parsing_const())
            | (u8::from(self.attrs.parsing_volatile()) << 1)
            | restrict_bit;
        let base_space = std::mem::take(&mut self.attrs.parsing_address_space);
        self.attrs.set_const(false);
        self.attrs.set_volatile(false);

        let mut qualifiers = vec![base_quals];
        let mut ptr_budget = 0u32;
        let level = self.parse_abstract_declarator_level(&mut ptr_budget);
        let result_type = level.apply_to(type_spec, base_space, Some(&mut qualifiers));

        self.attrs = saved_attrs;
        (result_type, qualifiers)
    }

    /// Parse a type-name NESTED inside an expression or another type context:
    /// the operand of a cast or compound literal, the argument of `typeof`,
    /// `sizeof`, `_Alignof`/`__alignof__`, `alignas`, `_Generic` associations
    /// and `_Atomic(...)`. A type-name is a specifier-qualifier-list followed
    /// by an optional abstract declarator (C17 6.7.7).
    ///
    /// Address-space scoping — the boundary the __typeof__-steal fix needs:
    /// `attrs.parsing_address_space` is the parser's pending-qualifier slot.
    /// It is SET by a `__seg_gs`/`__seg_fs` token wherever one appears, and
    /// TAKEN (mem::take) by the `*` arms of the declarator parsers. When a
    /// nested type-name is parsed while an ENCLOSING declaration has a
    /// pending qualifier (the kernel's `extern __seg_gs __typeof__(struct
    /// irq_stack *) hardirq_stack_ptr;` — the `__seg_gs` belongs to the
    /// declared object), a `*` inside the nested abstract declarator would
    /// otherwise steal the enclosing qualifier: the typeof type silently
    /// gains the segment, the declaration snapshot reads Default, and every
    /// access to the object compiles as a plain RIP-relative reference to
    /// the static per-CPU image instead of %gs:.
    ///
    /// The nested type-name therefore starts from a CLEAN slot — the
    /// enclosing value is saved, the slot cleared, and the full type-name
    /// (specifier-qualifier-list + abstract declarator, so a qualifier the
    /// nested type-name sets BEFORE its own base type, as in
    /// `(__seg_fs unsigned long *)40`, still reaches its own `*` arm) is
    /// parsed — after which the enclosing value is restored, on every exit
    /// path including failure and caller-side backtracking (the restore
    /// happens before this function returns, so the caller rewinding
    /// `self.pos` cannot resurrect a clobbered slot).
    /// `parse_nested_type_name`, also returning the per-pointer-level CVR bits
    /// of the type name's abstract declarator (index `L-1` is pointer level
    /// `L`). Callers that only need the type drop them.
    ///
    /// Calling conventions are scoped the same way, in both directions.  The
    /// convention pending for an enclosing declaration is not the nested
    /// type name's, and the one a type name is written with ends with it:
    ///
    /// ```c
    /// ((int __attribute__((fastcall)) (*)(int))p)(1) + ((int (*)(int))q)(2);
    /// ```
    ///
    /// called `q` as a `fastcall` function too -- the attribute stayed
    /// pending behind the first cast, for the next function type parsed,
    /// which could as well be the next declaration of the block.
    pub(super) fn parse_nested_type_name_with_quals(&mut self) -> Option<(TypeSpecifier, Vec<u8>)> {
        let enclosing_address_space = self.attrs.parsing_address_space;
        self.attrs.parsing_address_space = AddressSpace::Default;
        let enclosing_conventions = self.attrs.take_conventions();
        let result = self.parse_type_specifier().map(|base| {
            let (ty, quals) = self.parse_abstract_declarator_suffix_quals(base);
            (ty, quals)
        });
        self.attrs.restore_conventions(enclosing_conventions);
        self.attrs.parsing_address_space = enclosing_address_space;
        result
    }

    pub(super) fn parse_nested_type_name(&mut self) -> Option<TypeSpecifier> {
        let enclosing_address_space = self.attrs.parsing_address_space;
        self.attrs.parsing_address_space = AddressSpace::Default;
        let enclosing_conventions = self.attrs.take_conventions();
        // The closure borrows `&mut self` after `parse_type_specifier` has
        // returned (no live borrow of the Option), so the mutable capture
        // is fine; the restore below still runs on both arms of the map.
        let result = self
            .parse_type_specifier()
            .map(|base| self.parse_abstract_declarator_suffix(base));
        self.attrs.restore_conventions(enclosing_conventions);
        self.attrs.parsing_address_space = enclosing_address_space;
        result
    }

    /// Parse an abstract declarator suffix: pointer(s), parenthesized pointer groups,
    /// and array dimensions after a type name. Used by cast expressions, sizeof,
    /// typeof, and _Alignof to avoid duplicating this logic.
    ///
    /// Input: base type already parsed.
    /// Output: type wrapped with pointer/array/function-pointer modifiers.
    ///
    /// Callers that enter this from a nested type-name context (casts,
    /// typeof arguments, ...) must go through `parse_nested_type_name`
    /// instead of calling `parse_type_specifier` + this function directly:
    /// the pending address-space qualifier needs the scoping described
    /// there. Entering with a qualifier set before this suffix's own base
    /// type (e.g. the cast `(__seg_fs unsigned long *)`) is legitimate —
    /// the leading `skip_cv_qualifiers`/`*` arms below capture it.
    /// `parse_abstract_declarator_suffix`, also collecting each pointer star's
    /// CVR bits in CType creation order (index `L-1` is pointer level `L`).
    pub(super) fn parse_abstract_declarator_suffix_quals(
        &mut self,
        result_type: TypeSpecifier,
    ) -> (TypeSpecifier, Vec<u8>) {
        self.skip_cv_qualifiers();
        let base_space = std::mem::take(&mut self.attrs.parsing_address_space);
        let mut ptr_budget = 0u32;
        let level = self.parse_abstract_declarator_level(&mut ptr_budget);
        if level.is_empty() {
            self.attrs.parsing_address_space = base_space;
            return (result_type, Vec::new());
        }
        let mut quals = Vec::new();
        let ty = level.apply_to(result_type, base_space, Some(&mut quals));
        (ty, quals)
    }

    pub(super) fn parse_abstract_declarator_suffix(
        &mut self,
        result_type: TypeSpecifier,
    ) -> TypeSpecifier {
        // Consume address space qualifiers that appear before the first '*'
        // e.g., typeof(var) __seg_gs * → __seg_gs sets parsing_address_space
        self.skip_cv_qualifiers();
        let base_space = std::mem::take(&mut self.attrs.parsing_address_space);
        let mut ptr_budget = 0u32;
        let level = self.parse_abstract_declarator_level(&mut ptr_budget);
        if level.is_empty() {
            self.attrs.parsing_address_space = base_space;
            result_type
        } else {
            level.apply_to(result_type, base_space, None)
        }
    }
}

#[cfg(test)]
mod enumerator_attribute_tests {
    use super::super::Parser;
    use crate::frontend::lexer::Lexer;

    #[test]
    fn enumerator_attributes_do_not_create_or_overwrite_constants() {
        for attribute in [
            "__attribute__((deprecated))",
            "[[deprecated]]",
            "__attribute__((deprecated(\"use base\"))) [[maybe_unused]]",
        ] {
            let source =
                format!("enum E {{ base = 4, alias {attribute} = base, next, last = -3 }};");
            let mut parser = Parser::new(Lexer::new(&source, 0).tokenize());
            parser.parse();
            for (name, value) in [("base", 4), ("alias", 4), ("next", 5), ("last", -3)] {
                assert_eq!(parser.enum_constants.get(name), Some(&value), "{source}");
            }
            assert!(!parser.enum_constants.contains_key("deprecated"));
            assert!(!parser.enum_constants.contains_key("maybe_unused"));
        }
    }
}

#[cfg(test)]
mod typeof_type_qualifier_tests {
    use super::super::Parser;
    use crate::frontend::lexer::Lexer;
    use crate::frontend::parser::ast::{CVR_CONST, ExternalDecl, TypeSpecifier};

    #[test]
    fn type_operand_qualifiers_are_scoped_and_preserved() {
        for (source, outer_const, base_const, pointer_quals, unqual) in [
            ("const __typeof__(int *) p;", true, false, vec![0], false),
            ("__typeof__(const int *) p;", false, true, vec![0], false),
            (
                "const __typeof__(int *const) p;",
                true,
                false,
                vec![CVR_CONST],
                false,
            ),
            (
                "__typeof__(const int *const *) p;",
                false,
                true,
                vec![CVR_CONST, 0],
                false,
            ),
            (
                "__typeof_unqual__(const int *const) p;",
                false,
                true,
                vec![CVR_CONST],
                true,
            ),
        ] {
            let mut parser = Parser::new(Lexer::new(source, 0).tokenize());
            let tu = parser.parse();
            let Some(ExternalDecl::Declaration(decl)) = tu.decls.first() else {
                panic!("expected declaration: {source}");
            };
            assert_eq!(decl.is_const(), outer_const, "{source}");
            let TypeSpecifier::TypeofType(_, quals) = &decl.type_spec else {
                panic!("expected typeof(type-name): {source}");
            };
            assert_eq!(quals.base_const, base_const, "{source}");
            assert_eq!(quals.pointer_quals, pointer_quals, "{source}");
            assert_eq!(quals.unqual, unqual, "{source}");
        }
    }

    #[test]
    fn type_operand_volatile_is_separate_from_outer_volatile() {
        for (source, outer_volatile, base_volatile, unqual) in [
            ("volatile __typeof__(int) x;", true, false, false),
            ("__typeof__(volatile int) x;", false, true, false),
            ("volatile __typeof__(volatile int) x;", true, true, false),
            ("__typeof_unqual__(volatile int) x;", false, true, true),
        ] {
            let mut parser = Parser::new(Lexer::new(source, 0).tokenize());
            let tu = parser.parse();
            let Some(ExternalDecl::Declaration(decl)) = tu.decls.first() else {
                panic!("expected declaration: {source}");
            };
            assert_eq!(decl.is_volatile(), outer_volatile, "{source}");
            let TypeSpecifier::TypeofType(_, quals) = &decl.type_spec else {
                panic!("expected typeof(type-name): {source}");
            };
            assert_eq!(quals.base_volatile, base_volatile, "{source}");
            assert_eq!(quals.unqual, unqual, "{source}");
        }
    }
}

/// `_Atomic` records `volatile` for the way the object is accessed (see
/// `ParsedDeclAttrs::set_atomic`); these pin the other half, that the parser
/// still says which of the two the program wrote.
#[cfg(test)]
mod atomic_provenance_tests {
    use super::super::Parser;
    use crate::frontend::lexer::Lexer;
    use crate::frontend::parser::ast::{
        CVR_VOLATILE, Declaration, DerivedDeclarator, ExternalDecl, TypeSpecifier,
    };

    fn parse(source: &str) -> (Parser, Vec<Declaration>) {
        let mut parser = Parser::new(Lexer::new(source, 0).tokenize());
        let tu = parser.parse();
        assert_eq!(parser.error_count, 0, "{source}");
        let decls = tu
            .decls
            .into_iter()
            .filter_map(|decl| match decl {
                ExternalDecl::Declaration(decl) => Some(decl),
                _ => None,
            })
            .collect();
        (parser, decls)
    }

    /// `(base_volatile, base_atomic, object_volatile, object_atomic)` of the
    /// declarator named `name`.
    fn flags(decls: &[Declaration], name: &str) -> (bool, bool, bool, bool) {
        let attrs = decls
            .iter()
            .flat_map(|decl| &decl.declarators)
            .find(|declarator| declarator.name == name)
            .map(|declarator| &declarator.attrs)
            .unwrap_or_else(|| panic!("no declarator `{name}`"));
        (
            attrs.base_volatile,
            attrs.base_atomic,
            attrs.object_volatile,
            attrs.object_atomic,
        )
    }

    #[test]
    fn an_atomic_specifier_is_volatile_for_the_access_and_says_where_from() {
        let (_, decls) = parse(
            "_Atomic int direct; _Atomic(long) spec; int _Atomic trailing; \
             volatile int vol; int plain; _Atomic int *pointee; \
             _Atomic int both, second; volatile int v_first, v_second;",
        );
        for name in ["direct", "spec", "trailing", "both", "second"] {
            assert_eq!(flags(&decls, name), (true, true, true, true), "{name}");
        }
        // `volatile` that was written: no atomic share in it.
        for name in ["vol", "v_first", "v_second"] {
            assert_eq!(flags(&decls, name), (true, false, true, false), "{name}");
        }
        assert_eq!(flags(&decls, "plain"), (false, false, false, false));
        // The pointee is atomic; the pointer is a plain object.
        assert_eq!(flags(&decls, "pointee"), (true, true, false, false));
        // An earlier declaration's `_Atomic` is not the next one's.
        let (_, decls) = parse("_Atomic int a; volatile int v; int p;");
        assert_eq!(flags(&decls, "v"), (true, false, true, false));
        assert_eq!(flags(&decls, "p"), (false, false, false, false));
    }

    #[test]
    fn a_typedef_name_carries_atomic_like_the_keyword() {
        let (parser, decls) = parse(
            "typedef _Atomic int at_int; typedef at_int at_alias; \
             typedef volatile int v_int; typedef int p_int; \
             at_int named; at_alias chained; v_int vol; p_int plain; \
             at_int *pointee; at_alias arr[4];",
        );
        for name in ["at_int", "at_alias"] {
            assert!(parser.typedef_base_atomic.contains(name), "{name}");
            // The access rule reads this set, and keeps reading it.
            assert!(parser.typedef_base_volatile.contains(name), "{name}");
        }
        assert!(!parser.typedef_base_atomic.contains("v_int"));
        assert!(parser.typedef_base_volatile.contains("v_int"));
        assert!(!parser.typedef_base_atomic.contains("p_int"));
        for name in ["named", "chained", "arr"] {
            let (base_volatile, base_atomic, ..) = flags(&decls, name);
            assert!(base_volatile && base_atomic, "{name}");
        }
        assert_eq!(flags(&decls, "pointee"), (true, true, false, false));
        let (base_volatile, base_atomic, ..) = flags(&decls, "vol");
        assert!(base_volatile && !base_atomic);
        assert_eq!(flags(&decls, "plain"), (false, false, false, false));
    }

    #[test]
    fn a_block_scope_typedef_gives_the_outer_name_its_atomic_back() {
        let (parser, _) = parse(
            "typedef _Atomic int cell; \
             int f(void) { { typedef long cell; cell inner = 0; (void)inner; } return 0; }",
        );
        assert!(parser.typedef_base_atomic.contains("cell"));
        let (parser, _) = parse(
            "typedef long cell; \
             int f(void) { { typedef _Atomic int cell; cell inner; (void)inner; } return 0; }",
        );
        assert!(!parser.typedef_base_atomic.contains("cell"));
        assert!(!parser.typedef_base_volatile.contains("cell"));
    }

    #[test]
    fn each_parameter_and_member_has_its_own_atomic() {
        let (_, decls) = parse(
            "void f(_Atomic int *a, volatile int *v, int *p, _Atomic int by_value, int last); \
             _Atomic int g(int inner), after;",
        );
        let Some(DerivedDeclarator::Function(params, ..)) = decls[0].declarators[0].derived.last()
        else {
            panic!("`f` is a function declarator");
        };
        let got: Vec<(bool, bool)> = params
            .iter()
            .map(|param| (param.is_volatile, param.is_atomic))
            .collect();
        assert_eq!(
            got,
            [
                (true, true),
                (true, false),
                (false, false),
                (true, true),
                (false, false),
            ]
        );
        assert!(params[1].volatile_written() && !params[0].volatile_written());
        // The parameter list of `g` does not take the declaration's
        // `_Atomic` away from the declarator behind it.
        assert_eq!(flags(&decls, "after"), (true, true, true, true));

        let (_, decls) = parse(
            "struct s { _Atomic int a; volatile int v; int p; \
                        struct { _Atomic long inner; int inner_plain; } nested; int tail; } \
             volatile outer;",
        );
        let TypeSpecifier::Struct(_, Some(fields), ..) = &decls[0].type_spec else {
            panic!("a struct definition");
        };
        let member = |name: &str| {
            fields
                .iter()
                .find(|field| field.name.as_deref() == Some(name))
                .unwrap_or_else(|| panic!("no member `{name}`"))
        };
        assert!(member("a").base_volatile && member("a").base_atomic);
        assert!(member("v").base_volatile_written());
        assert!(!member("a").base_volatile_written());
        for name in ["p", "nested", "tail"] {
            assert!(
                !member(name).base_volatile && !member(name).base_atomic,
                "{name}"
            );
        }
        let TypeSpecifier::Struct(_, Some(inner), ..) = &member("nested").type_spec else {
            panic!("a nested struct definition");
        };
        assert!(inner[0].base_atomic && inner[0].base_volatile);
        assert!(!inner[1].base_atomic && !inner[1].base_volatile);
        // The members' `_Atomic` is not the object's, and the object's own
        // `volatile` was written.
        assert_eq!(flags(&decls, "outer"), (true, false, true, false));
    }

    #[test]
    fn an_array_of_a_typedef_d_atomic_pointer_has_atomic_elements() {
        let (parser, decls) = parse(
            "typedef int *_Atomic AP; typedef int *volatile VP; \
             AP one; AP slots[8]; VP v_slots[8]; AP *indirect;",
        );
        assert!(parser.typedef_object_atomic.contains("AP"));
        assert!(!parser.typedef_base_atomic.contains("AP"));
        assert!(!parser.typedef_object_atomic.contains("VP"));
        // The typedef's object qualifier is the declared object's ...
        assert_eq!(flags(&decls, "one"), (false, false, true, false));
        // ... and an array's elements', where the base flag carries it.
        let (base_volatile, base_atomic, ..) = flags(&decls, "slots");
        assert!(base_volatile && base_atomic);
        let (base_volatile, base_atomic, ..) = flags(&decls, "v_slots");
        assert!(base_volatile && !base_atomic);
        assert_eq!(flags(&decls, "indirect"), (false, false, false, false));
    }

    #[test]
    fn an_atomic_specifier_naming_a_pointer_is_kept_as_one_type() {
        // `_Atomic(char *) p` is an atomic pointer; `_Atomic char *p` is a
        // pointer to an atomic `char`. A member's declarator is folded into
        // its specifier, so the two would be the same `Pointer(Char)` there:
        // the specifier form is the unit `typeof_unqual(char *)` is.
        let (_, decls) = parse(
            "struct s { _Atomic(char *) unit; _Atomic char *pointee; _Atomic(int) scalar; }; \
             _Atomic(char *) g_unit; _Atomic char *g_pointee;",
        );
        let TypeSpecifier::Struct(_, Some(fields), ..) = &decls[0].type_spec else {
            panic!("expected a struct definition, got {:?}", decls[0].type_spec);
        };
        assert!(
            matches!(&fields[0].type_spec, TypeSpecifier::TypeofType(inner, quals)
                if matches!(**inner, TypeSpecifier::Pointer(..)) && quals.unqual),
            "{:?}",
            fields[0].type_spec
        );
        assert!(!matches!(
            fields[1].type_spec,
            TypeSpecifier::TypeofType(..)
        ));
        assert!(matches!(fields[2].type_spec, TypeSpecifier::Int));
        assert!(fields.iter().all(|f| f.base_atomic));
        assert!(matches!(decls[1].type_spec, TypeSpecifier::TypeofType(..)));
        assert!(matches!(decls[2].type_spec, TypeSpecifier::Char));
    }

    #[test]
    fn a_stars_own_atomic_writes_no_volatile() {
        let (_, decls) = parse("int *_Atomic ap; int *volatile vp; int *_Atomic *pap;");
        let star = |name: &str, level: usize| {
            let declarator = decls
                .iter()
                .flat_map(|decl| &decl.declarators)
                .find(|declarator| declarator.name == name)
                .unwrap_or_else(|| panic!("no declarator `{name}`"));
            match &declarator.derived[level] {
                DerivedDeclarator::Pointer(_, cvr) => *cvr,
                other => panic!("`{name}` level {level} is {other:?}"),
            }
        };
        // The pointer object is accessed as a volatile one ...
        assert_eq!(flags(&decls, "ap"), (false, false, true, true));
        // ... and its star records no `volatile`, where a written one does:
        // what it records is the `_Atomic` itself.
        assert_eq!(star("ap", 0) & CVR_VOLATILE, 0);
        assert_eq!(
            star("ap", 0) & crate::frontend::parser::ast::CVR_ATOMIC,
            crate::frontend::parser::ast::CVR_ATOMIC
        );
        assert_eq!(star("vp", 0) & crate::frontend::parser::ast::CVR_ATOMIC, 0);
        assert_eq!(
            star("pap", 0) & crate::frontend::parser::ast::CVR_ATOMIC,
            crate::frontend::parser::ast::CVR_ATOMIC
        );
        assert_eq!(star("pap", 1) & crate::frontend::parser::ast::CVR_ATOMIC, 0);
        assert_eq!(star("vp", 0) & CVR_VOLATILE, CVR_VOLATILE);
        assert_eq!(star("pap", 0) & CVR_VOLATILE, 0);
        assert_eq!(flags(&decls, "pap"), (false, false, false, false));
    }
}
