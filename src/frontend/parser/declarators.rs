// Declarator parsing: handles the C declarator syntax (the part after the type
// specifier that defines the name and type modifiers like pointers, arrays,
// and function parameters).
//
// C declarators follow an "inside-out" rule: int (*fp)(int) means fp is a
// pointer to a function returning int, read from the name outward. This module
// handles the recursive parsing needed for this grammar.

use super::ast::*;
use super::parse::{ModeKind, Parser};
use crate::common::source::Span;
use crate::common::types::AddressSpace;
use crate::frontend::lexer::token::TokenKind;

/// One parenthesized/top-level grammar production of an abstract declarator:
/// `stars  ( inner_level )?  suffixes*`.
///
/// Walking from the outermost level inward (`level -> level.core -> ...`) visits
/// type modifiers from the base type specifier inward toward the omitted identifier,
/// matching C11 6.7.7's inside-out abstract-declarator semantics at arbitrary
/// nesting depth while preserving per-star address-space and CVR qualifiers.
pub(super) struct AbstractDeclaratorLevel {
    /// Leading `*` (or `^`) qualifiers in left-to-right written order: `(address_space, cvr_bits)`.
    pub stars: Vec<(AddressSpace, u8)>,
    /// Optional grouped `( abstract-declarator )` core.
    pub core: Option<Box<AbstractDeclaratorLevel>>,
    /// Direct postfix `[size]` and `(params)` suffixes in left-to-right written order.
    pub suffixes: Vec<AbstractDeclSuffix>,
}

pub(super) enum AbstractDeclSuffix {
    Array(Option<Box<Expr>>),
    Function(
        Vec<ParamDecl>,
        bool,
        bool,
        Option<crate::common::types::CallingConvention>,
    ),
}

impl AbstractDeclaratorLevel {
    pub(super) fn is_empty(&self) -> bool {
        self.stars.is_empty() && self.core.is_none() && self.suffixes.is_empty()
    }

    /// Fold this abstract declarator tree onto `(base, base_space)`, optionally
    /// recording per-layer CVR qualifier bitmasks for `__builtin_types_compatible_p`.
    pub(super) fn apply_to(
        &self,
        mut ty: TypeSpecifier,
        mut space: AddressSpace,
        mut quals: Option<&mut Vec<u8>>,
    ) -> TypeSpecifier {
        let mut cur = Some(self);
        while let Some(level) = cur {
            for &(star_space, star_cvr) in &level.stars {
                ty = match ty {
                    TypeSpecifier::BareFunction(ret, params, variadic, has_prototype, abi)
                        if space == AddressSpace::Default =>
                    {
                        TypeSpecifier::FunctionPointer(ret, params, variadic, has_prototype, abi)
                    }
                    other => TypeSpecifier::Pointer(Box::new(other), space),
                };
                if let Some(q) = quals.as_deref_mut() {
                    q.push(star_cvr);
                }
                space = star_space;
            }
            for suffix in level.suffixes.iter().rev() {
                match suffix {
                    AbstractDeclSuffix::Array(dim) => {
                        ty = TypeSpecifier::Array(Box::new(ty), dim.clone());
                        if let Some(q) = quals.as_deref_mut() {
                            q.push(0);
                        }
                    }
                    AbstractDeclSuffix::Function(params, variadic, has_prototype, abi) => {
                        ty = TypeSpecifier::BareFunction(
                            Box::new(ty),
                            params.clone(),
                            *variadic,
                            *has_prototype,
                            abi.unwrap_or_default(),
                        );
                        if let Some(q) = quals.as_deref_mut() {
                            q.clear();
                            q.push(0);
                        }
                        space = AddressSpace::Default;
                    }
                }
            }
            cur = level.core.as_deref();
        }
        ty
    }
}

/// Where a run of `[...]` suffixes sits relative to the parameter's
/// OUTERMOST array type derivation. C11 6.7.6.3p7 permits `static` and
/// type qualifiers ONLY there, and ONLY in its first `[` `]`; a later
/// dimension, a pointer-to-array derivation, or a function-returning
/// array is never such a derivation.
/// The two C11 6.7.6.3p1 constraint violations a declarator can form by
/// combining array suffixes with a function parameter list.
#[derive(Clone, Copy)]
enum ArrayFunctionError {
    ArrayOfFunctions,
    FunctionReturningArray,
}

/// What [`Parser::parse_declarator_with_attrs`] returns:
/// (name, derived, mode_kind, has_common, aligned_value, is_packed).
pub(super) type DeclaratorParts = (
    Option<String>,
    Vec<DerivedDeclarator>,
    Option<ModeKind>,
    bool,
    Option<usize>,
    bool,
);

/// A calling convention written inside a declarator's parentheses, on its
/// way to the type those parentheses are derived from.
struct InsideConvention {
    conventions: super::parse::PendingConventions,
    /// The type it was written for has turned out to be a pointer.  GCC
    /// lets the attribute through to the function such a pointer points
    /// to, and no further.
    through_pointer: bool,
    /// Where the parentheses open, for the warning when it applies to
    /// nothing.
    span: Span,
}

#[derive(Clone, Copy)]
enum ArrayDerivation {
    /// This run is (part of) the outermost derivation; `prior` counts the
    /// dimensions of it already parsed by a parenthesised group.
    Outermost { prior: usize },
    /// A nested derivation: `static`/qualifiers are never legal here.
    Nested,
}

impl Parser {
    pub(super) fn parse_declarator(&mut self) -> (Option<String>, Vec<DerivedDeclarator>) {
        let (name, derived, _, _, _, _) = self.parse_declarator_with_attrs();
        (name, derived)
    }

    /// Parse a declarator, also returning attribute info:
    /// (name, derived, mode_kind, has_common, aligned_value, is_packed)
    pub(super) fn parse_declarator_with_attrs(&mut self) -> DeclaratorParts {
        self.parse_declarator_level(false).0
    }

    /// One level of a declarator: the whole of it (`nested` false), or what
    /// stands inside a pair of its parentheses.
    ///
    /// # Where a calling convention goes
    ///
    /// GCC applies an attribute to the type that has been built when the
    /// attribute is reached, building from the specifiers outwards
    /// (`decl_attributes`, `function_type_required`), and lets one that
    /// needs a function type through a pointer to one.  So (measured with
    /// GCC 16.2, `-m32`, `regparm(3)` and `fastcall`):
    ///
    /// * among the specifiers, in front of the declarator or behind it, the
    ///   attribute is the declared entity's -- a function's, or the
    ///   function's that a declared pointer points to, and nobody's
    ///   otherwise:
    ///
    ///   ```c
    ///   int RP f(int);              // f
    ///   int RP (*p)(int);           // the function p points to
    ///   int RP (*get(int))(char);   // get, not the function it returns
    ///   int RP (*table[2])(int);    // warning: only applies to function types
    ///   int RP (**pp)(int);         // the same warning
    ///   ```
    ///
    /// * inside parentheses it is written for the type those parentheses
    ///   are derived from, which the suffix behind them makes:
    ///
    ///   ```c
    ///   int (RP *p)(int);           // the function p points to
    ///   int (RP *table[2])(int);    // the functions the elements point to
    ///   int (RP *get(int))(char);   // the function `get` returns, not get
    ///   ```
    ///
    /// The second return value is a convention written inside this level's
    /// parentheses for which this level has no suffix: the enclosing level
    /// places it.
    fn parse_declarator_level(
        &mut self,
        nested: bool,
    ) -> (DeclaratorParts, Option<InsideConvention>) {
        let level_start = self.peek_span();
        let mut derived = Vec::with_capacity(4);

        let mut pre_aligned: Option<usize> = None;
        let mut is_packed = false;
        // `_spec` keeps the placement records for the declaration's
        // `-Wattributes` verdict; the clearing variant is for attribute
        // lists that belong to something other than a declaration.
        let (pre_packed, pre_align, _, _, _) = self.parse_gcc_attributes_spec();
        is_packed = is_packed || pre_packed;
        if let Some(a) = pre_align {
            pre_aligned = Some(pre_aligned.map_or(a, |prev: usize| prev.max(a)));
        }

        // Parse pointer(s) with optional qualifiers and attributes.
        //
        // POINTER_CONST must describe the DECLARED OBJECT's own
        // qualification -- the star immediately left of the identifier --
        // and never an inner pointer level.  Stars are consumed
        // left-to-right, so every iteration first CLEARS the flag; after
        // the loop it holds the last star's qualifier run, which is
        // exactly the outermost level:
        //
        //     char *const p       -> true   (the one star is outermost)
        //     short *const *gp    -> false  (gp stays writable; the const
        //                                     qualifies its POINTEE)
        //     int *const a, *b;   -> a: true, b: false (no cross-declarator
        //                                     leakage either)
        //
        // The previous accumulate-across-stars behavior classified the
        // mutable `gp` above as read-only, so `classify_global` routed it
        // to `.data.rel.ro`; the dynamic loader's RELRO mprotect made the
        // page read-only and the first run-time store through/to `gp`
        // took SIGSEGV (found by Csmith seed 20260928 vs GCC; minimal
        // repro tests/regression/pointer_const_multi_level_relro.c).
        // Bounded: see POINTER_DEPTH_BUDGET. The span is taken BEFORE
        // consuming so the diagnostic points at the offending `*`.
        // `volatile` written before the first `*` belongs to the specifier
        // (not one an earlier declarator's star left in the flag).
        let spec_volatile = self.attrs.parsing_volatile() && !self.attrs.volatile_from_stars;
        // Likewise `restrict` (legal there only on a typedef'd pointer base).
        let spec_restrict = self.attrs.parsing_restrict();
        let typedef_use = self.attrs.parsing_typedef_use();
        let typedef_object_volatile = self.attrs.parsing_typedef_object_volatile();
        let typedef_object_atomic = self.attrs.parsing_typedef_object_atomic();
        // `_Atomic` in the specifiers, and `restrict`/`_Atomic` after the
        // most recent `*`, by the same rule.
        let spec_atomic = self.attrs.parsing_atomic();
        let (object_space, last_star_volatile, last_star_restrict, last_star_atomic) =
            self.parse_pointer_prefix(&mut derived, spec_restrict, spec_atomic);

        // Parse the direct-declarator part
        // Space of the object declared by a parenthesised inner declarator
        // (`long (*__seg_gs ap)[4]`). The inner call records it in
        // `declarator_object_space`, which the outer call must not overwrite.
        let mut inner_object_space = AddressSpace::Default;
        // The inner declarator's object qualifiers: when it has a `*`, the
        // declared object is that pointer (`int (*_Atomic p)[3]`).
        let mut inner_object_quals = (false, false);
        // ... and whether that pointer is itself volatile (`int (*volatile
        // f)(int)`): the inner call's answer, which the outer call's own
        // derivations (the parameter list, the array bound) say nothing of.
        let mut inner_object_volatile = false;
        // A convention written inside the parentheses, to be placed below.
        let mut inside: Option<InsideConvention> = None;
        let (name, inner_derived) = if let TokenKind::Identifier(n) = self.peek() {
            let n = n.clone();
            // A *definition* reports `-Wstrict-prototypes` at its name, a
            // declaration at its start (gcc-16, measured). Parameter lists
            // parsed below would overwrite this, so they save and restore it.
            self.attrs.last_decl_name_span = Some(self.peek_span());
            self.advance();
            (Some(n), Vec::new())
        } else if matches!(self.peek(), TokenKind::LParen) && self.is_paren_declarator() {
            let save = self.pos;
            let open_paren = self.peek_span();
            self.advance(); // consume '('
            // A convention written inside the parentheses is not the
            // declaration's, and the declaration's is not written for
            // anything inside them.
            let enclosing = self.attrs.take_conventions();
            let ((inner_name, inner_derived, ..), carried) = self.parse_declarator_level(true);
            let written_inside = self.attrs.take_conventions();
            self.attrs.restore_conventions(enclosing);
            inside = carried.or_else(|| {
                written_inside.attribute().map(|_| InsideConvention {
                    conventions: written_inside,
                    through_pointer: false,
                    span: open_paren,
                })
            });
            inner_object_space = self.attrs.declarator_object_space;
            inner_object_quals = (
                self.attrs.declarator_object_restrict,
                self.attrs.declarator_object_atomic,
            );
            inner_object_volatile = self.attrs.declarator_object_volatile;
            if !self.consume_if(&TokenKind::RParen) {
                self.pos = save;
                inside = None;
                inner_object_space = AddressSpace::Default;
                inner_object_quals = (false, false);
                inner_object_volatile = false;
                (None, Vec::new())
            } else {
                (inner_name, inner_derived)
            }
        } else {
            (None, Vec::new())
        };

        // Parse outer suffixes: array dimensions and function params.  A
        // parenthesised inner declarator without `*` (`(g(void))`) ends in the
        // suffix the outer ones wrap directly.
        let inner_derived_has_pointer = inner_derived
            .iter()
            .any(|d| matches!(d, DerivedDeclarator::Pointer(..)));
        let mut outer_suffixes = self.parse_declarator_suffixes(name.as_deref(), &inner_derived);

        // A convention from inside the parentheses: for the type they are
        // derived from.  That is what this level's first suffix makes; with
        // no suffix here it is this level's pointer, through one of which
        // the attribute reaches a function, or what the level above makes.
        let mut carried = None;
        if let Some(inside) = inside {
            let stars = derived.len();
            match outer_suffixes.first_mut() {
                Some(DerivedDeclarator::Function(_, _, _, cc)) => *cc = inside.conventions.typed(),
                Some(_) => self.convention_applies_to_no_function(&inside),
                None if nested && stars == 0 => carried = Some(inside),
                None if nested && stars == 1 && !inside.through_pointer => {
                    carried = Some(InsideConvention {
                        through_pointer: true,
                        ..inside
                    });
                }
                None if nested => self.convention_applies_to_no_function(&inside),
                // The whole declarator derives no function type.  Where
                // the specifiers name one (`fn_t (RP *p);`) GCC applies the
                // attribute to it; that is not done here, nor for the same
                // attribute written among the specifiers (`fn_t RP *p;`).
                None => {}
            }
        }

        // Combine using inside-out rule
        let mut combined = self.combine_declarator_parts(derived, inner_derived, outer_suffixes);

        let before_post_attributes = self.pos;
        let post_attribute_span = self.peek_span();
        let (post_packed, post_aligned, mode_kind, has_common, _) =
            self.parse_gcc_attributes_spec();
        if self.pos != before_post_attributes
            && matches!(
                combined.last(),
                Some(DerivedDeclarator::Function(_, _, false, _))
            )
            && self.is_type_specifier()
        {
            // A GNU attribute after an identifier-list closes a declaration;
            // it cannot sit between a K&R declarator and its declaration-list.
            // Keep recovering, but never emit a function for this invalid form.
            self.emit_error(
                "attributes must precede a K&R function declarator",
                post_attribute_span,
            );
        }
        is_packed = is_packed || post_packed;
        let aligned = match (pre_aligned, post_aligned) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        // The declaration's convention -- written among the specifiers, in
        // front of this declarator or behind it -- is the declared
        // entity's.  (Inside parentheses the enclosing level reads what is
        // pending.)
        if !nested {
            self.place_declaration_convention(&mut combined, level_start);
        }

        // The outermost stars name the object when present; otherwise the
        // parenthesised declarator's object space stands.
        // The object is volatile by its last declarator part only: a pointer
        // level's qualifier, or the specifier's when nothing is derived. An
        // array or function object is not itself volatile.
        // A typedef'd volatile pointer declared as an array (`VIP arr[2]`, with
        // `typedef int *volatile VIP`) makes every element a volatile object.
        // For an array the base flag is the element qualifier, so it carries
        // the typedef's object qualifier here. Pointer derivations (`VIP *pp`)
        // are not widened: their pointee qualifier cannot be expressed by this
        // single bit (see `pointee_expr_is_volatile`).
        let typedef_element_volatile = typedef_use
            && typedef_object_volatile
            && !combined.is_empty()
            && combined
                .iter()
                .all(|d| matches!(d, DerivedDeclarator::Array(_)));
        self.attrs.declarator_base_volatile = spec_volatile || typedef_element_volatile;
        self.attrs.declarator_base_restrict = spec_restrict;
        // The element qualifier a typedef'd atomic pointer brings to an array
        // of them (`typedef int *_Atomic AP; AP slots[8];`) is as little a
        // written `volatile` as the specifiers' own `_Atomic`.
        self.attrs.declarator_base_atomic =
            spec_atomic || (typedef_element_volatile && typedef_object_atomic);
        // Locals and globals read the declaration-wide flag (see
        // `d.set_volatile(attrs.parsing_volatile())` in declarations.rs), so the
        // element qualifier must also be carried there.
        if typedef_element_volatile {
            self.attrs.set_volatile(true);
            // ... and with it, where it came from: the declarators behind
            // this one read both flags as their specifiers'.
            if typedef_object_atomic {
                self.attrs.set_atomic(true);
            }
        }
        let inner_has_pointer = inner_derived_has_pointer;
        self.attrs.declarator_object_volatile = if inner_has_pointer {
            // `int (*volatile f)(int)`, `long (*volatile ap)[4]`: the object
            // is the parenthesised pointer, and the qualifier behind its `*`
            // is the object's.  (Only `restrict` and `_Atomic` were read
            // from the inner declarator; a volatile pointer to a function
            // was an ordinary one.)
            inner_object_volatile
        } else {
            match combined.last() {
                // A typedef name's object qualifier is the typedef's own
                // (`typedef int *volatile VIP`) or one written beside the
                // name (`volatile fn_t f`), which the specifiers fold into
                // the same flag where they read the keyword.  The base
                // qualifier (`spec_volatile` on a typedef use: `typedef
                // volatile int *VPI`) is the pointee's or the element's.
                None if typedef_use => typedef_object_volatile,
                None => spec_volatile,
                Some(DerivedDeclarator::Pointer(..)) => last_star_volatile.unwrap_or(false),
                Some(_) => false,
            }
        };
        let all_arrays = !combined.is_empty()
            && combined
                .iter()
                .all(|d| matches!(d, DerivedDeclarator::Array(_)));
        (
            self.attrs.declarator_object_restrict,
            self.attrs.declarator_object_atomic,
        ) = if inner_has_pointer {
            inner_object_quals
        } else {
            match combined.last() {
                None => (false, spec_atomic),
                Some(DerivedDeclarator::Pointer(..)) => (last_star_restrict, last_star_atomic),
                Some(_) if all_arrays => (false, spec_atomic),
                Some(_) => (false, false),
            }
        };
        self.attrs.declarator_object_space = if object_space == AddressSpace::Default {
            inner_object_space
        } else {
            object_space
        };
        (
            (name, combined, mode_kind, has_common, aligned, is_packed),
            carried,
        )
    }

    /// The array dimensions and parameter lists that follow a declarator's
    /// name or parenthesised group, in source order.  `inner_derived` is
    /// what the parentheses hold: a group without `*` (`(g(void))`) ends in
    /// the suffix these wrap directly, which decides whether the first one
    /// here composes with it (C11 6.7.6.3p1).
    ///
    /// A parameter list is pushed without a calling convention; the
    /// caller gives it one, once it is known which function type an
    /// attribute was written for.
    fn parse_declarator_suffixes(
        &mut self,
        name: Option<&str>,
        inner_derived: &[DerivedDeclarator],
    ) -> Vec<DerivedDeclarator> {
        let mut outer_suffixes = Vec::with_capacity(4);
        let mut innermost_suffix_is_function = if inner_derived
            .iter()
            .any(|d| matches!(d, DerivedDeclarator::Pointer(..)))
        {
            None
        } else {
            inner_derived.last().and_then(|d| match d {
                DerivedDeclarator::Function(..) => Some(true),
                DerivedDeclarator::Array(_) => Some(false),
                _ => None,
            })
        };
        loop {
            match self.peek() {
                TokenKind::LBracket if !self.is_c23_attr_start() => {
                    let open_bracket = self.peek_span();
                    self.check_suffix_composition(
                        innermost_suffix_is_function,
                        false,
                        name,
                        open_bracket,
                    );
                    innermost_suffix_is_function = Some(false);
                    self.advance();
                    // C99 array parameter declarators can have qualifiers and 'static':
                    // [static restrict const 10], [restrict n], [const], etc.
                    // Skip all qualifiers and 'static' before the size expression.
                    self.skip_array_qualifiers();
                    let size = if matches!(self.peek(), TokenKind::RBracket) {
                        None
                    } else if matches!(self.peek(), TokenKind::Star)
                        && self.pos + 1 < self.tokens.len()
                        && matches!(self.tokens[self.pos + 1].kind, TokenKind::RBracket)
                    {
                        // C99 VLA star syntax: [*] or [const *] means unspecified VLA size
                        self.advance(); // consume '*'
                        None
                    } else {
                        Some(Box::new(self.parse_expr()))
                    };
                    self.expect_closing(&TokenKind::RBracket, open_bracket);
                    outer_suffixes.push(DerivedDeclarator::Array(size));
                }
                TokenKind::LParen => {
                    let open_paren = self.peek_span();
                    self.check_suffix_composition(
                        innermost_suffix_is_function,
                        true,
                        name,
                        open_paren,
                    );
                    innermost_suffix_is_function = Some(true);
                    let saved_name_span = self.attrs.last_decl_name_span;
                    let (params, variadic, has_prototype) = self.parse_param_list();
                    self.attrs.last_decl_name_span = saved_name_span;
                    // `-Wstrict-prototypes`: `int f();` declares a function but
                    // not a prototype. GCC's verdict belongs to the whole
                    // declaration (it also fires for an unprototyped type
                    // nested in a parameter) and is reported at the
                    // declaration's location, so the fact is recorded here and
                    // reported by the declaration funnel. C23 makes `()` a
                    // prototype, which is why the flag is only set for the
                    // older dialects (measured: `-std=gnu17` warns,
                    // `-std=c23` does not).
                    let _ = has_prototype;
                    // Its convention is given below, once it is known
                    // which function type the attribute was written for.
                    outer_suffixes.push(DerivedDeclarator::Function(
                        params,
                        variadic,
                        has_prototype,
                        None,
                    ));
                }
                _ => break,
            }
        }
        outer_suffixes
    }

    /// Gives the calling convention pending for a declaration to the entity
    /// `derived` declares: its last derivation, where that is a function or
    /// a pointer to one.  Called when a declarator is complete and again
    /// where a declaration reads attributes behind it (an asm label stands
    /// between the declarator and those).
    pub(super) fn place_declaration_convention(
        &mut self,
        derived: &mut [DerivedDeclarator],
        span: Span,
    ) {
        if self.attrs.parsing_calling_convention.is_none() {
            return;
        }
        let derives_function = derived.iter().any(|d| {
            matches!(
                d,
                DerivedDeclarator::Function(..) | DerivedDeclarator::FunctionPointer(..)
            )
        });
        match derived.last_mut() {
            Some(
                DerivedDeclarator::Function(_, _, _, cc)
                | DerivedDeclarator::FunctionPointer(_, _, _, cc),
            ) => *cc = self.attrs.parsing_calling_convention.take(),
            // An array of pointers to functions, a pointer to such a
            // pointer: the attribute is written for neither kind of type,
            // and the functions further in are not its.
            Some(_) if derives_function => {
                let ignored = InsideConvention {
                    conventions: self.attrs.take_conventions(),
                    through_pointer: false,
                    span,
                };
                self.convention_applies_to_no_function(&ignored);
            }
            // No function type is derived here.  The specifiers may name
            // one (`fn_t RP f;`, `typedef fn_t RP *p_t;`): the
            // declaration's own records (`parsing_regparm`,
            // `parsing_fastcall`) carry the attribute to
            // `type_builder::apply_named_function_convention`.  The typed
            // convention has no function type to go to and must not wait
            // for the next one parsed -- one in the initializer, say.
            _ => self.attrs.parsing_calling_convention = None,
        }
    }

    /// GCC's verdict on a calling convention written where no function
    /// type is: the attribute is ignored, with this warning.
    fn convention_applies_to_no_function(&mut self, convention: &InsideConvention) {
        if let Some(name) = convention.conventions.attribute() {
            self.attribute_warning(
                format!("'{name}' attribute only applies to function types"),
                convention.span,
                false,
            );
        }
    }

    /// Consume the leading `*` levels of a declarator and return the declared
    /// object's address space plus the qualifier run of the last (outermost)
    /// star.  Each level keeps its own CVR/address-space bits in `derived`;
    /// only the last level describes the object itself.  The caller supplies
    /// the specifier-level `restrict`/`_Atomic` flags to restore after each
    /// star, so a pointee qualifier cannot leak into the next level.
    fn parse_pointer_prefix(
        &mut self,
        derived: &mut Vec<DerivedDeclarator>,
        spec_restrict: bool,
        spec_atomic: bool,
    ) -> (AddressSpace, Option<bool>, bool, bool) {
        let mut star_depth = 0u32;
        // Space written after the most recent `*`. After the loop it is the
        // space after the LAST `*`, the one adjacent to the name: that pointer
        // is the declared object (`long *__seg_gs p` puts `p` in %gs), while a
        // qualifier on an earlier `*` belongs to the pointee (`long *__seg_gs *p`).
        let mut object_space = AddressSpace::Default;
        // `volatile` written after the most recent `*` (the last one is the
        // object's own qualifier).
        let mut last_star_volatile: Option<bool> = None;
        let mut last_star_restrict = false;
        let mut last_star_atomic = false;
        loop {
            let star_span = self.peek_span();
            if !self.consume_if(&TokenKind::Star) {
                break;
            }
            star_depth += 1;
            if !self.enter_pointer_level(star_depth, star_span) {
                break;
            }
            // Only the outermost level's qualifiers describe the object.
            self.attrs.set_pointer_const(false);
            // The base-specifier space already sits in the slot; keep it, and
            // collect only the qualifier written after this `*`.
            let base_space =
                std::mem::replace(&mut self.attrs.parsing_address_space, AddressSpace::Default);
            // Isolate this star's `volatile` so the last star's can be read
            // back; the declaration-wide flag keeps the union, as before.
            let outer_volatile = self.attrs.parsing_volatile();
            self.attrs.set_volatile(false);
            // Likewise `restrict`/`_Atomic`: the specifiers' `_Atomic` is the
            // pointee's (`_Atomic int *p`), not this star's.
            self.attrs.set_restrict(false);
            self.attrs.set_atomic(false);
            self.skip_cv_qualifiers();
            let star_volatile = self.attrs.parsing_volatile();
            self.attrs.set_volatile(outer_volatile || star_volatile);
            if star_volatile && !outer_volatile {
                self.attrs.volatile_from_stars = true;
            }
            last_star_volatile = Some(star_volatile);
            last_star_restrict = self.attrs.parsing_restrict();
            last_star_atomic = self.attrs.parsing_atomic();
            self.attrs.set_restrict(spec_restrict);
            self.attrs.set_atomic(spec_atomic);
            let star_space = std::mem::replace(&mut self.attrs.parsing_address_space, base_space);
            // Each star keeps its own qualifiers (see `DerivedDeclarator::Pointer`):
            // the space and the CVR run written after it. A middle level's
            // `const` (`int *const *p`) is invisible in `CType`, so it has to
            // ride on the declarator or the read-only check cannot see it.
            // The qualifiers the star wrote: an `_Atomic` there set
            // `volatile` for the way the pointer is accessed, and is not one
            // (see `DeclAttributes::base_atomic`); it is recorded as itself.
            let star_cvr = u8::from(self.attrs.parsing_pointer_const())
                | (u8::from(star_volatile && !last_star_atomic) << 1)
                | (u8::from(last_star_restrict) << 2)
                | (u8::from(last_star_atomic) * CVR_ATOMIC);
            // The last star's is also the declared object's space.
            derived.push(DerivedDeclarator::Pointer(star_space, star_cvr));
            object_space = star_space;
            self.skip_gcc_extensions();
        }
        (
            object_space,
            last_star_volatile,
            last_star_restrict,
            last_star_atomic,
        )
    }

    /// Determine if a '(' starts a parenthesized declarator vs. a parameter list.
    pub(super) fn is_paren_declarator(&self) -> bool {
        let mut idx = self.pos + 1;
        while idx + 1 < self.tokens.len()
            && matches!(self.tokens[idx].kind, TokenKind::LBracket)
            && matches!(self.tokens[idx + 1].kind, TokenKind::LBracket)
        {
            idx += 2;
            let mut depth = 1usize;
            while idx < self.tokens.len() {
                match self.tokens[idx].kind {
                    TokenKind::LBracket => depth += 1,
                    TokenKind::RBracket => {
                        depth -= 1;
                        if depth == 0 {
                            idx += 1;
                            if idx < self.tokens.len()
                                && matches!(self.tokens[idx].kind, TokenKind::RBracket)
                            {
                                idx += 1;
                            }
                            break;
                        }
                    }
                    _ => {}
                }
                idx += 1;
            }
        }
        if idx >= self.tokens.len() {
            return false;
        }
        match &self.tokens[idx].kind {
            TokenKind::Star | TokenKind::Caret => true,
            TokenKind::LParen | TokenKind::LBracket => true,
            TokenKind::Attribute | TokenKind::Extension => true,
            TokenKind::Identifier(name) => {
                // Typedef name -> parameter list; regular name -> declarator
                !self.typedefs.contains(name) || self.shadowed_typedefs.contains(name)
            }
            TokenKind::RParen | TokenKind::Ellipsis => false,
            TokenKind::Void
            | TokenKind::Char
            | TokenKind::Short
            | TokenKind::Int
            | TokenKind::Long
            | TokenKind::Float
            | TokenKind::Double
            | TokenKind::Signed
            | TokenKind::Unsigned
            | TokenKind::Struct
            | TokenKind::Union
            | TokenKind::Enum
            | TokenKind::Const
            | TokenKind::Volatile
            | TokenKind::Static
            | TokenKind::Extern
            | TokenKind::Register
            | TokenKind::Typedef
            | TokenKind::Inline
            | TokenKind::Bool
            | TokenKind::Typeof
            | TokenKind::TypeofUnqual
            | TokenKind::Noreturn
            | TokenKind::Restrict
            | TokenKind::Complex
            | TokenKind::Atomic
            | TokenKind::Auto
            | TokenKind::Alignas
            | TokenKind::Builtin => false,
            _ => false,
        }
    }

    /// Combine declarator parts using C's inside-out rule.
    ///
    /// For `int (*fp)(int)`:
    ///   outer_pointers: []
    ///   inner_derived: [Pointer]
    ///   outer_suffixes: [Function([int])]
    ///   Result: [Pointer, FunctionPointer([int])]
    /// C11 6.7.6.3p1 and 6.7.6.2p1: a function cannot return an array or a
    /// function, and an array element cannot be a function.  Within one
    /// direct declarator each suffix derives the type of the one before it
    /// (`g(void)[2]`: `g` is a function returning an array), so the pair of
    /// adjacent suffixes decides it; `(*f(void))[3]` is valid because the
    /// `*` separates them.  `prev_is_function` describes the suffix the new
    /// one follows (`None`: there is none, or a `*` intervenes).  Wording is
    /// GCC 16.2's.
    fn check_suffix_composition(
        &mut self,
        prev_is_function: Option<bool>,
        next_is_function: bool,
        name: Option<&str>,
        span: Span,
    ) {
        let subject = name.map_or_else(|| "type name".to_string(), |n| format!("'{n}'"));
        let message = match (prev_is_function, next_is_function) {
            (Some(true), false) => format!("{subject} declared as function returning an array"),
            (Some(true), true) => format!("{subject} declared as function returning a function"),
            (Some(false), true) => format!("declaration of {subject} as array of functions"),
            (Some(false), false) | (None, _) => return,
        };
        self.emit_error(message, span);
    }

    fn combine_declarator_parts(
        &self,
        mut outer_pointers: Vec<DerivedDeclarator>,
        inner_derived: Vec<DerivedDeclarator>,
        outer_suffixes: Vec<DerivedDeclarator>,
    ) -> Vec<DerivedDeclarator> {
        if inner_derived.is_empty() && outer_suffixes.is_empty() {
            return outer_pointers;
        }

        if inner_derived.is_empty() {
            outer_pointers.extend(outer_suffixes);
            return outer_pointers;
        }

        // Check for function pointer: inner has Pointer(s), outer starts with Function
        let inner_only_ptr_and_array = inner_derived.iter().all(|d| {
            matches!(
                d,
                DerivedDeclarator::Pointer(..) | DerivedDeclarator::Array(_)
            )
        });
        let inner_has_pointer = inner_derived
            .iter()
            .any(|d| matches!(d, DerivedDeclarator::Pointer(..)));
        let outer_starts_with_function = matches!(
            outer_suffixes.first(),
            Some(DerivedDeclarator::Function(..))
        );

        if inner_only_ptr_and_array
            && inner_has_pointer
            && outer_starts_with_function
            && outer_suffixes.len() == 1
        {
            // In C's inside-out reading of declarations:
            //   outer_pointers = return-type pointers (e.g., the `*` in `int *`)
            //   inner_derived = declarator pointers/arrays from inside parens
            //   outer_suffixes = [Function(...)]
            //
            // The LAST Pointer in inner_derived is the function pointer syntax
            // marker (the `(*` in `(*fp)`). Any preceding Pointers in inner_derived
            // are extra indirection levels (e.g., `(**fpp)` has two Pointers — the
            // first is extra indirection, the second is the syntax marker).
            //
            // Layout: outer_pointers ++ [syntax_marker_ptr, FunctionPointer] ++ extra_inner_ptrs ++ inner_arrays
            //
            // Example: `int *(*fp)(int)` → outer=[Pointer], inner=[Pointer]
            //   result: [Pointer, Pointer, FunctionPointer] — one return-type ptr, one syntax ptr
            //
            // Example: `int (**fpp)(int,int)` → outer=[], inner=[Pointer, Pointer]
            //   result: [Pointer, FunctionPointer, Pointer] — syntax ptr + fptr, then extra indirection
            //
            // Example: `int *(**fpp)(int)` → outer=[Pointer], inner=[Pointer, Pointer]
            //   result: [Pointer, Pointer, FunctionPointer, Pointer]
            let mut result = outer_pointers;

            // Count inner pointers. The last one is the function pointer syntax marker.
            // All others are extra indirection levels placed AFTER the FunctionPointer.
            let inner_ptr_count = inner_derived
                .iter()
                .filter(|d| matches!(d, DerivedDeclarator::Pointer(..)))
                .count();
            // The syntax marker is the inner declarator's LAST `*`; it owns the
            // qualifiers of that star (`int (*const fp)(void)` declares a
            // const function-pointer object). The entry is rebuilt below, so
            // carry the CVR run over instead of dropping it with the pointer.
            let marker_cvr = inner_derived
                .iter()
                .rev()
                .find_map(|d| match d {
                    DerivedDeclarator::Pointer(_, cvr) => Some(*cvr),
                    _ => None,
                })
                .unwrap_or(0);
            let extra_indirection_ptrs = if inner_ptr_count > 0 {
                inner_ptr_count - 1
            } else {
                0
            };

            // Emit the function pointer syntax marker + FunctionPointer
            result.push(DerivedDeclarator::Pointer(
                AddressSpace::Default,
                marker_cvr,
            ));
            if let Some(DerivedDeclarator::Function(params, variadic, has_prototype, abi)) =
                outer_suffixes.into_iter().next()
            {
                result.push(DerivedDeclarator::FunctionPointer(
                    params,
                    variadic,
                    has_prototype,
                    abi,
                ));
            }

            // Emit extra indirection Pointers (beyond the syntax marker)
            for _ in 0..extra_indirection_ptrs {
                result.push(DerivedDeclarator::Pointer(AddressSpace::Default, 0));
            }

            // Emit inner arrays (for array of function pointers, e.g., `int (*fps[10])(int)`)
            for d in &inner_derived {
                if matches!(d, DerivedDeclarator::Array(_)) {
                    result.push(d.clone());
                }
            }

            return result;
        }

        // Check for pointer-to-array: inner contains Pointer(s) with optional arrays,
        // outer is all Array(s). Handle inside-out rule correctly:
        //
        // For `int (*p)[3][6]`: inner=[Pointer], outer=[Array(3), Array(6)]
        //   Split inner at pointer: pre_ptr=[], post_ptr=[]
        //   Result: [] ++ [Array(3), Array(6)] ++ [Pointer] ++ [] = [Array(3), Array(6), Pointer]
        //
        // For `int ((*(p))[3])[6]`: inner=[Array(3), Pointer], outer=[Array(6)]
        //   Split inner at pointer: pre_ptr=[Array(3)], post_ptr=[]
        //   Result: [Array(3)] ++ [Array(6)] ++ [Pointer] ++ [] = [Array(3), Array(6), Pointer]
        //
        // For `int (*ptrs[2])[4]`: inner=[Pointer, Array(2)], outer=[Array(4)]
        //   Split inner at pointer: pre_ptr=[], post_ptr=[Array(2)]
        //   Result: [] ++ [Array(4)] ++ [Pointer] ++ [Array(2)] = [Array(4), Pointer, Array(2)]
        let outer_only_arrays = outer_suffixes
            .iter()
            .all(|d| matches!(d, DerivedDeclarator::Array(_)));
        if inner_only_ptr_and_array && inner_has_pointer && outer_only_arrays {
            // Split inner_derived at the last Pointer:
            // - pre_ptr_arrays: arrays before the last pointer (part of pointee type)
            // - post_ptr_arrays: arrays after the last pointer (variable's own array dimensions)
            let last_ptr_idx = inner_derived
                .iter()
                .rposition(|d| matches!(d, DerivedDeclarator::Pointer(..)))
                .expect("inner_has_pointer is true, so a Pointer must exist");
            let mut result = outer_pointers;
            // 1. Arrays from inner that come before the pointer (pointee array dimensions)
            for d in &inner_derived[..last_ptr_idx] {
                if matches!(d, DerivedDeclarator::Array(_)) {
                    result.push(d.clone());
                }
            }
            // 2. Outer array suffixes (also pointee dimensions)
            result.extend(outer_suffixes);
            // 3. Pointer(s)
            for d in &inner_derived[..=last_ptr_idx] {
                if matches!(d, DerivedDeclarator::Pointer(..)) {
                    result.push(d.clone());
                }
            }
            // 4. Arrays from inner that come after the pointer (variable's array dims)
            for d in &inner_derived[last_ptr_idx + 1..] {
                result.push(d.clone());
            }
            return result;
        }

        // Function declarator returning a function pointer (C89 "obscure" form),
        // e.g. sqlite3 fts3_hash.c:
        //   static int (*ftsHashFunction(int keyClass))(const void*,int) { ... }
        // and the nested variant
        //   int (*(*f(int))(char))(long);
        //
        // Shape: the parenthesized inner declarator is itself a *function*
        // declarator (`*name(A)` → inner = [Pointer, Function(A), ...]) and the
        // outer suffix is the parameter list of the *returned* function pointer
        // (`(B)` → outer_suffixes = [Function(B)]).
        //
        // C reads this inside-out: `f` is a function taking A returning a
        // pointer to a function taking B returning the base type. In the
        // derived-list encoding consumed by `build_full_ctype_with_base` and
        // `build_return_type`, that is:
        //   outer_pointers ++ [Pointer, FunctionPointer(B)] ++ inner[1..]
        // i.e. the inner's leading syntax-marker `*` binds to the outer suffix
        // to form the returned-function-pointer core, and the rest of the inner
        // declarator (ending in Function(A) — the function's own parameters,
        // which funcdef detection expects at derived.last()) follows.
        //
        // For the nested variant, inner is already the combined
        // [Pointer, FunctionPointer(char), Function(int)] from the recursive
        // parse, and the same rewrite yields
        // [Pointer, FunctionPointer(long), Pointer, FunctionPointer(char), Function(int)].
        //
        // Restricted to shapes where the inner's leading `*` is the free syntax
        // marker for the outer suffix: the inner must end in Function (the
        // function's own parameter list) and no Pointer in the remainder may
        // bind directly to a Function (which would mean a
        // pointer-to-pointer-to-function return like `int (**f(int))(char)`;
        // those fall through to the general case rather than being silently
        // mis-encoded). This accepts arbitrary nesting depth, since each
        // recursive combine emits `[Pointer, FunctionPointer, ...]` chains in
        // which every Pointer is immediately consumed by a FunctionPointer.
        // When the parenthesized inner declarator already contains a `Function`
        // or `FunctionPointer` core (e.g. `*g(int)`, `*(*p)(int)`, `**f(int)`,
        // `*(*p[3])(int)`, `*get_arr(int)`, `*(*fp)(int)`), split `inner_derived`
        // at that FIRST function/function-pointer core (including its preceding
        // syntax-marker `Pointer`):
        //   inner_prefix = &inner_derived[..fn_core_idx]
        //   inner_rest   = &inner_derived[fn_core_idx..]
        // `inner_prefix` holds the return-type modifiers of the inner callable
        // that were written inside the current `(...)` group, so outer `[N]` or
        // `(params)` suffixes bind to `inner_prefix` in exact inside-out order
        // before `inner_rest` (the inner callable's own core and outer modifiers).
        let first_fn_core_idx = inner_derived
            .iter()
            .position(|d| {
                matches!(
                    d,
                    DerivedDeclarator::Function(..) | DerivedDeclarator::FunctionPointer(..)
                )
            })
            .map(|pos| {
                if matches!(inner_derived[pos], DerivedDeclarator::FunctionPointer(..))
                    && pos > 0
                    && matches!(inner_derived[pos - 1], DerivedDeclarator::Pointer(..))
                {
                    pos - 1
                } else {
                    pos
                }
            });

        if let Some(fn_core_idx) = first_fn_core_idx {
            let inner_prefix = &inner_derived[..fn_core_idx];
            let inner_rest = &inner_derived[fn_core_idx..];

            if !outer_suffixes.is_empty()
                && outer_only_arrays
                && let Some(last_ptr_idx) = inner_prefix
                    .iter()
                    .rposition(|d| matches!(d, DerivedDeclarator::Pointer(..)))
            {
                // Callable returning pointer-to-array:
                //   `int (*get_arr(int))[4]` -> [Array(4), Pointer, Function([int])]
                //   `int (*(*fp)(int))[4]`   -> [Array(4), Pointer, Pointer, FunctionPointer([int])]
                let mut result = outer_pointers;
                for d in &inner_prefix[..last_ptr_idx] {
                    if matches!(d, DerivedDeclarator::Array(_)) {
                        result.push(d.clone());
                    }
                }
                result.extend(outer_suffixes);
                for d in &inner_prefix[..=last_ptr_idx] {
                    if matches!(d, DerivedDeclarator::Pointer(..)) {
                        result.push(d.clone());
                    }
                }
                result.extend_from_slice(&inner_prefix[last_ptr_idx + 1..]);
                result.extend_from_slice(inner_rest);
                return result;
            }

            if outer_starts_with_function
                && outer_suffixes.len() == 1
                && let Some(first_ptr_idx) = inner_prefix
                    .iter()
                    .position(|d| matches!(d, DerivedDeclarator::Pointer(..)))
            {
                // Callable (function, N-level function pointer, or array/pointer
                // of function pointers) returning a function pointer (or pointer
                // to function pointer):
                //   `int (*g(int))(char)`          -> [Pointer, FP([char]), Function([int])]
                //   `void (*(*p)(int))(char)`      -> [Pointer, FP([char]), Pointer, FP([int])]
                //   `int (*(*(*p)(int))(long))(c)` -> [Pointer, FP([c]), Pointer, FP([long]), Pointer, FP([int])]
                //   `int (**f(int))(char)`         -> [Pointer, FP([char]), Pointer, Function([int])]
                //   `int (*(*p[3])(int))(char)`    -> [Pointer, FP([char]), Pointer, FP([int]), Array(3)]
                let mut result = outer_pointers;
                result.extend_from_slice(&inner_prefix[..first_ptr_idx]);
                result.push(inner_prefix[first_ptr_idx].clone());
                if let Some(DerivedDeclarator::Function(params, variadic, has_prototype, abi)) =
                    outer_suffixes.into_iter().next()
                {
                    result.push(DerivedDeclarator::FunctionPointer(
                        params,
                        variadic,
                        has_prototype,
                        abi,
                    ));
                }
                result.extend_from_slice(&inner_prefix[first_ptr_idx + 1..]);
                result.extend_from_slice(inner_rest);
                return result;
            }
        }

        // General case: outer_pointers ++ outer_suffixes ++ inner_derived
        outer_pointers.extend(outer_suffixes);
        outer_pointers.extend(inner_derived);
        outer_pointers
    }

    /// Parse a function parameter list: (params...) or (void) or ().
    ///
    /// The alignment pending when a parameter list begins belongs to the
    /// ENCLOSING declaration, not to the parameters.  For
    /// `__attribute__((aligned(64))) void f(int x)` the specifier-level
    /// alignment is already in `parsed_alignas` when the `(` is reached, and the
    /// per-parameter capture inside the list merges into that slot and takes it,
    /// so the function silently lost its own alignment -- for every NON-EMPTY
    /// parameter list, while `f(void)` and `f()` kept it.  Measured against GCC
    /// 14, which honours the attribute in both spellings: the earlier version of
    /// this file honoured it only for parameterless functions, in both the
    /// definition channel and the prototype channel (the prototype channel has
    /// the same take, so a declaration `aligned(64) void f(int x);` registered
    /// nothing).  Hold the value aside for the duration of the list instead: the
    /// per-parameter take then only ever sees a parameter's OWN attributes,
    /// which is also what removes the leak into the next parameter that the take
    /// exists to prevent.
    pub(super) fn parse_param_list(&mut self) -> (Vec<ParamDecl>, bool, bool) {
        // The enclosing declaration's convention is not a parameter's, and
        // a parameter's is not the enclosing declaration's.
        let decl_conventions = self.attrs.take_conventions();
        let decl_use_attrs = std::mem::take(&mut self.attrs.use_attrs);
        let decl_unused = self.attrs.parsing_maybe_unused();
        self.attrs.set_maybe_unused(false);
        let decl_alignas = self.attrs.parsed_alignas.take();
        let decl_alignas_type = self.attrs.parsed_alignas_type.take();
        // The enclosing declaration's volatile and typedef-use state is read
        // after its declarator (`volatile int f(int a)`), so a parameter's
        // own specifiers must not leave it behind.
        let decl_volatile = self.attrs.parsing_volatile();
        let decl_atomic = self.attrs.parsing_atomic();
        let decl_typedef_use = self.attrs.parsing_typedef_use();
        let decl_typedef_object = self.attrs.parsing_typedef_object_volatile();
        let decl_typedef_object_atomic = self.attrs.parsing_typedef_object_atomic();
        let decl_storage = self.attrs.take_storage_classes();
        // A pending vector_size/ext_vector_type from the ENCLOSING
        // declaration is the FUNCTION RETURN TYPE's attribute:
        //   __attribute__((vector_size(16))) int f(v4si x) { return x; }
        // Declarators (and hence parameter lists) are parsed BEFORE
        // parse_function_def builds the return type, so a parameter list
        // must not see or consume the return type's attribute. Each
        // parameter consumes only its OWN pending attribute via
        // apply_pending_vector_attr; hold the enclosing one aside for the
        // whole list and restore it at the single exit point, just like
        // parsed_alignas above.
        let decl_vector_size = self.attrs.parsing_vector_size.take();
        let decl_vector_size_expr = self.attrs.parsing_vector_size_expr.take();
        let decl_ext_vector_nelem = self.attrs.parsing_ext_vector_nelem.take();
        let result = self.parse_param_list_inner();
        // Single restore point, deliberately: every exit from the list --
        // including the K&R identifier-list path -- goes through here, so no
        // early return can drop an enclosing declaration's alignment.
        self.attrs.restore_conventions(decl_conventions);
        self.attrs.use_attrs = decl_use_attrs;
        self.attrs.set_maybe_unused(decl_unused);
        self.attrs.parsed_alignas = decl_alignas;
        self.attrs.parsed_alignas_type = decl_alignas_type;
        self.attrs.set_volatile(decl_volatile);
        self.attrs.set_atomic(decl_atomic);
        self.attrs.set_typedef_use(decl_typedef_use);
        self.attrs.set_typedef_object_volatile(decl_typedef_object);
        self.attrs
            .set_typedef_object_atomic(decl_typedef_object_atomic);
        self.attrs.restore_storage_classes(decl_storage);
        self.attrs.parsing_vector_size = decl_vector_size;
        self.attrs.parsing_vector_size_expr = decl_vector_size_expr;
        self.attrs.parsing_ext_vector_nelem = decl_ext_vector_nelem;
        result
    }

    fn parse_param_list_inner(&mut self) -> (Vec<ParamDecl>, bool, bool) {
        let open = self.peek_span();
        self.expect_context(&TokenKind::LParen, "for parameter list");
        let mut params = Vec::with_capacity(8);
        let mut variadic = false;

        if matches!(self.peek(), TokenKind::RParen) {
            self.advance();
            // C23 changes an empty parameter list into a prototype with no
            // parameters. Earlier dialects retain the historical unspecified
            // parameter list; the dialect is selected before parsing.
            return (params, variadic, self.c23);
        }

        // Handle (void)
        if matches!(self.peek(), TokenKind::Void) {
            let save = self.pos;
            self.advance();
            if matches!(self.peek(), TokenKind::RParen) {
                self.advance();
                // `(void)` is an explicit zero-parameter prototype in every C
                // dialect, including C90 and GNU17.
                return (params, variadic, true);
            }
            self.pos = save;
        }

        // Check for K&R-style identifier list
        if let TokenKind::Identifier(name) = self.peek() {
            if (!self.typedefs.contains(name) || self.shadowed_typedefs.contains(name))
                && !self.is_type_specifier()
            {
                return self.parse_kr_identifier_list();
            }
        }

        // C11 6.2.1p7: each parameter's name (and any inline enum constants in a
        // parameter specifier) enters scope until the enclosing prototype ends
        // (or, for a function definition, is re-entered for its body).
        let enum_mark = self.enum_scope_log.len();
        let saved_shadowed = self.shadowed_typedefs.clone();
        self.param_list_depth += 1;

        loop {
            if matches!(self.peek(), TokenKind::Ellipsis) {
                self.advance();
                variadic = true;
                break;
            }
            let Some(param) = self.parse_single_param_decl() else {
                break;
            };
            if let Some(pname) = param.name.as_deref() {
                if self.is_parser_enum_constant(pname) {
                    self.hide_enum_constant(pname);
                }
                if self.typedefs.contains(pname) && !self.shadowed_typedefs.contains(pname) {
                    self.shadowed_typedefs.insert(pname.to_string());
                }
            }
            params.push(param);

            if !self.consume_if(&TokenKind::Comma) {
                break;
            }
        }

        self.param_list_depth -= 1;
        self.shadowed_typedefs = saved_shadowed;
        self.restore_enum_scope(enum_mark);

        self.expect_closing(&TokenKind::RParen, open);
        (params, variadic, true)
    }

    /// Parse one typed parameter declaration inside a parameter list.
    fn parse_single_param_decl(&mut self) -> Option<ParamDecl> {
        self.attrs.use_attrs = Default::default();
        self.attrs.set_maybe_unused(false);
        // A parameter's calling convention is its own: not the one the
        // parameter before it named (`fastcall` there and `regparm` here
        // are not the two on one function that is an error).
        self.attrs.restore_conventions(Default::default());
        // Save noreturn before skip_gcc_extensions() so that a noreturn attribute
        // on a function pointer parameter (e.g. `__attribute__((__noreturn__)) fn_ptr_t`)
        // doesn't leak to the enclosing function declaration.
        let saved_noreturn = self.attrs.parsing_noreturn();
        // Parse pre-name GCC attributes (e.g. `__attribute__((aligned(16))) int x`)
        // instead of skipping them, so a pre-name aligned attribute is
        // honored exactly like the _Alignas pre-name spelling.
        let (_, pre_align, _, _, _) = self.parse_gcc_attributes();
        if let Some(a) = pre_align {
            self.attrs.parsed_alignas = Some(
                self.attrs
                    .parsed_alignas
                    .map_or(a, |prev: usize| prev.max(a)),
            );
        }
        // Save and reset parsing_const to detect if this parameter's base type is const.
        let saved_const = self.attrs.parsing_const();
        self.attrs.set_const(false);
        // The pointer-star `const` is per parameter too (`f(int a, int
        // *const p)` must not leak p's star const into `a`'s declarator).
        let saved_pointer_const = self.attrs.parsing_pointer_const();
        self.attrs.set_pointer_const(false);
        // Likewise `restrict`: an earlier parameter's star or specifier
        // (`int *restrict *a, const char **b`) is not `b`'s.
        let saved_restrict = self.attrs.parsing_restrict();
        self.attrs.set_restrict(false);
        // Each parameter's volatile and typedef qualifiers are its own
        // (`VI p, int y`: `y` is not volatile), so clear them before its
        // specifiers are parsed. Likewise `_Atomic`.
        self.attrs.set_volatile(false);
        self.attrs.set_atomic(false);
        self.attrs.set_typedef_use(false);
        self.attrs.set_typedef_object_volatile(false);
        self.attrs.set_noreturn(saved_noreturn);
        // Each parameter's named address space is its own.
        self.attrs.parsing_address_space = AddressSpace::Default;
        self.attrs.take_storage_classes();
        let Some(mut type_spec) = self.parse_type_specifier() else {
            self.attrs.set_const(saved_const);
            self.attrs.set_pointer_const(saved_pointer_const);
            self.attrs.set_restrict(saved_restrict);
            self.attrs.set_noreturn(saved_noreturn);
            return None;
        };
        // The `transparent_union` attribute written on this parameter's own
        // union spelling. Taken here, before the declarator runs, so it
        // cannot leak into the next parameter's declaration.
        let base_transparent_union = self.attrs.parsing_transparent_union();
        self.attrs.set_transparent_union(false);
        // Wrap the parameter's OWN vector attribute into its base
        // spec, before any pointer/array declarator layers (vector-1.c).
        type_spec = self.apply_param_vector_attr(type_spec);
        // Snapshot the declaration-level named address space NOW, before
        // the declarator parser runs.
        let param_addr_space = std::mem::take(&mut self.attrs.parsing_address_space);
        let param_span = self.peek_span();
        // Capture whether the base type (before pointer declarators) was const.
        let param_is_const = self.attrs.parsing_const();
        let param_is_volatile = self.attrs.parsing_volatile();
        let param_is_atomic = self.attrs.parsing_atomic();
        let param_base_restrict = self.attrs.parsing_restrict();
        let (
            name,
            pointer_depth,
            array_dims,
            is_func_ptr,
            ptr_to_array_dims,
            fptr_param_decls,
            fptr_variadic,
            fptr_has_prototype,
            inner_ptr_depth,
            param_is_restrict,
            paren_ptr_total,
            star_quals,
            paren_star_quals,
            outer_fn_returns,
        ) = self.parse_param_declarator_full();
        let adjusted_cvr = self.attrs.param_adjusted_cvr;
        self.check_parameter_storage(
            name.as_deref(),
            param_span,
            param_addr_space,
            pointer_depth == 0
                && inner_ptr_depth == 0
                && array_dims.is_empty()
                && ptr_to_array_dims.is_empty()
                && !is_func_ptr,
        );
        self.merge_param_post_align();
        let param_alignment = self.attrs.parsed_alignas.take();
        let param_alignas_type = self.attrs.parsed_alignas_type.take();
        self.skip_gcc_extensions();

        let leading_depth = if paren_ptr_total > 0 {
            pointer_depth + 1 - paren_ptr_total
        } else {
            pointer_depth
        };
        let trailing_depth = if paren_ptr_total > 0 {
            paren_ptr_total
        } else {
            0
        };
        for level in 0..leading_depth {
            let space = if level == 0 {
                param_addr_space
            } else {
                star_quals
                    .get(level as usize - 1)
                    .map(|(space, _)| *space)
                    .unwrap_or(AddressSpace::Default)
            };
            type_spec = TypeSpecifier::Pointer(Box::new(type_spec), space);
        }
        // Pointer-to-array: int (*p)[N][M], int (**p)[N][M]
        if !ptr_to_array_dims.is_empty() {
            for dim in ptr_to_array_dims.iter().rev() {
                type_spec = TypeSpecifier::Array(Box::new(type_spec), dim.clone());
            }
        }
        let mut pointer_quals = vec![0u8; pointer_depth as usize];
        for (index, (_, cvr)) in star_quals.iter().enumerate() {
            if let Some(slot) = pointer_quals.get_mut(index) {
                *slot = *cvr;
            }
        }
        for _ in 0..trailing_depth {
            type_spec = TypeSpecifier::Pointer(Box::new(type_spec), AddressSpace::Default);
        }

        // Wrap any outer return-type function-pointer layers (from outermost
        // to innermost) before decaying the parameter's own function/array core.
        for (ret_params, ret_variadic, ret_has_prototype, extra_ptrs) in
            outer_fn_returns.into_iter().rev()
        {
            type_spec = TypeSpecifier::FunctionPointer(
                Box::new(type_spec),
                ret_params,
                ret_variadic,
                ret_has_prototype,
                crate::common::types::CallingConvention::Default,
            );
            for _ in 0..extra_ptrs {
                type_spec = TypeSpecifier::Pointer(Box::new(type_spec), AddressSpace::Default);
            }
        }

        // Array params: outermost dimension decays to pointer.
        let mut vla_size_exprs = Vec::with_capacity(2);
        if let Some(expr) = self.attrs.param_group_array_dim.take() {
            vla_size_exprs.push(expr);
        }
        if !array_dims.is_empty() {
            if let Some(Some(expr)) = array_dims.first() {
                vla_size_exprs.push((**expr).clone());
            }
            for dim in array_dims.iter().skip(1).rev() {
                type_spec = TypeSpecifier::Array(Box::new(type_spec), dim.clone());
            }
            type_spec = TypeSpecifier::Pointer(Box::new(type_spec), AddressSpace::Default);
        }

        // Function pointers decay to pointer
        if is_func_ptr {
            type_spec = TypeSpecifier::Pointer(Box::new(type_spec), AddressSpace::Default);
        }

        let param_pointer_const = self.attrs.parsing_pointer_const();
        self.attrs.set_const(saved_const);
        self.attrs.set_pointer_const(saved_pointer_const);
        self.attrs.set_restrict(saved_restrict);
        self.attrs.set_noreturn(saved_noreturn);
        Some(ParamDecl {
            span: param_span,
            maybe_unused: self.attrs.parsing_maybe_unused(),
            use_attrs: std::mem::take(&mut self.attrs.use_attrs),
            type_spec,
            name,
            alignment: param_alignment,
            alignas_type: param_alignas_type,
            fptr_params: fptr_param_decls,
            fptr_variadic,
            fptr_has_prototype,
            fptr_calling_convention: self
                .attrs
                .parsing_calling_convention
                .take()
                .unwrap_or_default(),
            is_const: param_is_const,
            is_volatile: param_is_volatile,
            is_atomic: param_is_atomic,
            // Only a plain union parameter is transparent. A pointer to the
            // union (`union {...} __attribute__((transparent_union)) *p`) is an
            // ordinary pointer to it.
            is_transparent_union: base_transparent_union && pointer_depth == 0,
            is_restrict: param_is_restrict,
            vla_size_exprs,
            decayed_array: !array_dims.is_empty(),
            fptr_inner_ptr_depth: inner_ptr_depth,
            pointer_depth,
            pointer_const: param_pointer_const,
            pointer_quals,
            base_restrict: param_base_restrict,
            paren_star_quals,
            adjusted_cvr,
        })
    }

    /// A direct `__attribute__((vector_size(N)))` in a PARAMETER's declaration
    /// specifiers forms a VECTOR PARAMETER, exactly as it does for a cast or
    /// compound literal. `ParamDecl` has no `vector_size` field, so leaving the
    /// attribute pending in parser state dropped it: the parameter stayed
    /// `int` and the first local declaration of the function body took the
    /// attribute instead (gcc.c-torture/compile/vector-1.c reported a "value
    /// of type 'int'" for `(vector float)t`). Wrap the BASE spec here, before
    /// pointer/array declarator layers are applied. A deferred
    /// `vector_size(EXPR)` cannot be represented on a ParamDecl, so reject it
    /// explicitly rather than leaking it into the next declaration.
    fn apply_param_vector_attr(&mut self, type_spec: TypeSpecifier) -> TypeSpecifier {
        let span = self.peek_span();
        let spec = self.apply_pending_vector_attr(type_spec);
        if self.attrs.parsing_vector_size_expr.take().is_some() {
            self.emit_error(
                "vector_size on a parameter must be a constant expression",
                span,
            );
        }
        spec
    }

    /// Post-name GCC attributes (`int x __attribute__((aligned(32)))`) are not
    /// consumed by the parameter declarator parser. Merge their `aligned`
    /// value with any pre-name or `_Alignas` alignment already captured.
    fn merge_param_post_align(&mut self) {
        let (_, post_align, _, _, _) = self.parse_gcc_attributes();
        if let Some(a) = post_align {
            self.attrs.parsed_alignas = Some(
                self.attrs
                    .parsed_alignas
                    .map_or(a, |prev: usize| prev.max(a)),
            );
        }
    }

    /// A parameter's storage constraints are independent of declarator
    /// construction. Check them once after its shape is known, retaining the
    /// original parameter span and register-storage exception.
    fn check_parameter_storage(
        &mut self,
        name: Option<&str>,
        span: Span,
        space: AddressSpace,
        direct_object: bool,
    ) {
        if self.attrs.take_storage_classes() != 0 {
            let message = match name {
                Some(name) => format!("storage class specified for parameter '{name}'"),
                None => "storage class specified for unnamed parameter".to_string(),
            };
            self.emit_error(message, span);
        }
        // Parameters have automatic storage; a named space can qualify a
        // pointee but cannot be the storage of a direct parameter object.
        if space != AddressSpace::Default && direct_object {
            self.emit_error(
                format!("'{space}' specified for parameter '{}'", name.unwrap_or("")),
                span,
            );
        }
    }

    /// The last parenthesised star describes the parameter object's storage,
    /// unlike earlier stars that describe pointees. Preserve the distinct
    /// GCC wording for unnamed parenthesised parameters.
    fn check_param_group_space(&mut self, name: Option<&str>, space: AddressSpace, span: Span) {
        if space != AddressSpace::Default {
            let message = match name {
                Some(name) => format!("'{space}' specified for parameter '{name}'"),
                None => format!("'{space}' specified for unnamed parameter"),
            };
            self.emit_error(message, span);
        }
    }

    /// One parameter star's exact CVR and named space. Reset per-star flags,
    /// then restore the declaration-wide unions; do not rescan qualifier tokens.
    fn parse_param_star_quals(&mut self) -> (AddressSpace, u8) {
        let base_space =
            std::mem::replace(&mut self.attrs.parsing_address_space, AddressSpace::Default);
        self.attrs.set_pointer_const(false);
        let outer_volatile = self.attrs.parsing_volatile();
        let outer_restrict = self.attrs.parsing_restrict();
        // The specifiers' `_Atomic` is the pointee's, not this star's.
        let outer_atomic = self.attrs.parsing_atomic();
        self.attrs.set_volatile(false);
        self.attrs.set_restrict(false);
        self.attrs.set_atomic(false);
        self.skip_cv_qualifiers();
        let star_volatile = self.attrs.parsing_volatile();
        let star_restrict = self.attrs.parsing_restrict();
        let star_atomic = self.attrs.parsing_atomic();
        // As for a declarator's star (`parse_pointer_prefix`): an `_Atomic`
        // set `volatile` for the access, and wrote none.
        let cvr = u8::from(self.attrs.parsing_pointer_const())
            | (u8::from(star_volatile && !star_atomic) << 1)
            | (u8::from(star_restrict) << 2)
            | (u8::from(star_atomic) * CVR_ATOMIC);
        self.attrs.set_volatile(outer_volatile || star_volatile);
        self.attrs.set_restrict(outer_restrict || star_restrict);
        self.attrs.set_atomic(outer_atomic);
        (
            std::mem::replace(&mut self.attrs.parsing_address_space, base_space),
            cvr,
        )
    }

    /// Parse a K&R-style identifier list: foo(a, b, c)
    fn parse_kr_identifier_list(&mut self) -> (Vec<ParamDecl>, bool, bool) {
        let mut params = Vec::with_capacity(8);
        while let TokenKind::Identifier(n) = self.peek() {
            let n = n.clone();
            let span = self.peek_span();
            self.advance();
            params.push(ParamDecl {
                span,
                maybe_unused: false,
                use_attrs: Default::default(),
                type_spec: TypeSpecifier::Int, // K&R default type
                name: Some(n),
                alignment: None,
                alignas_type: None,
                fptr_params: None,
                fptr_variadic: false,
                fptr_has_prototype: false,
                fptr_calling_convention: crate::common::types::CallingConvention::Default,
                is_const: false,
                is_volatile: false,
                is_atomic: false,
                is_transparent_union: false,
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
            });
            if !self.consume_if(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen);
        (params, false, false)
    }

    /// Parse a parameter declarator with full type information.
    /// Returns (name, pointer_depth, array_dims, is_func_ptr, ptr_to_array_dims,
    /// fptr_params, fptr_variadic, fptr_has_prototype, fptr_inner_ptr_depth).
    #[allow(clippy::type_complexity)]
    pub(super) fn parse_param_declarator_full(
        &mut self,
    ) -> (
        Option<String>,
        u32,
        Vec<Option<Box<Expr>>>,
        bool,
        Vec<Option<Box<Expr>>>,
        Option<Vec<ParamDecl>>,
        bool,
        bool,
        u32,
        bool,
        // Pointer levels contributed by a parenthesized pointer-to-array
        // declarator (`(*p)[N]` → 1, `(**p)[N]` → 2), 0 otherwise.  The
        // CALLER needs the split: these bind to the array suffix from the
        // OUTSIDE, while the leading stars bind to the base type from the
        // inside (see the construction in parse_param_list).
        u32,
        Vec<(AddressSpace, u8)>,
        // The parenthesised stars' CVR bits (see `ParamDecl::paren_star_quals`).
        Vec<u8>,
        Vec<(Vec<ParamDecl>, bool, bool, u32)>,
    ) {
        let param_start = self.peek_span();
        // Reset before the declarator group: array qualifiers may be parsed
        // INSIDE a parenthesised group (`int (a[const 4])`), so resetting
        // after it would silently discard the adjusted pointer's const.
        self.attrs.param_adjusted_cvr = 0;
        self.attrs.param_group_array_dim = None;
        let mut pointer_depth: u32 = 0;
        let mut is_restrict = false;
        // Space written after each leading `*`, in written order (see
        // `DerivedDeclarator::Pointer`): `star_spaces[k]` qualifies the pointee
        // of the pointer built by star k+2.
        let mut star_quals: Vec<(AddressSpace, u8)> = Vec::new();
        loop {
            // Bounded: see POINTER_DEPTH_BUDGET. The span is taken before
            // consuming so the diagnostic points at the offending `*`.
            let star_span = self.peek_span();
            if !self.consume_if(&TokenKind::Star) {
                break;
            }
            pointer_depth += 1;
            if !self.enter_pointer_level(pointer_depth, star_span) {
                break;
            }
            let quals = self.parse_param_star_quals();
            is_restrict |= quals.1 & CVR_RESTRICT != 0;
            star_quals.push(quals);
            // Also skip __attribute__(...) after pointer qualifiers.
            // E.g., `int * __attribute__((unused)) p` is valid GNU C.
            self.skip_gcc_extensions();
        }
        let mut array_dims: Vec<Option<Box<Expr>>> = Vec::new();
        let mut is_func_ptr = false;
        let mut ptr_to_array_dims: Vec<Option<Box<Expr>>> = Vec::new();
        let mut fptr_params: Option<Vec<ParamDecl>> = None;
        let mut fptr_variadic = false;
        let mut fptr_has_prototype = false;
        let mut fptr_inner_ptr_depth: u32 = 0;
        let mut paren_ptr_total: u32 = 0;
        let mut paren_star_quals: Vec<u8> = Vec::new();
        let mut outer_fn_returns: Vec<(Vec<ParamDecl>, bool, bool, u32)> = Vec::new();

        let had_paren_decl = matches!(self.peek(), TokenKind::LParen) && self.is_paren_declarator();
        let name = if had_paren_decl {
            self.parse_paren_param_declarator(
                &mut pointer_depth,
                &mut array_dims,
                &mut is_func_ptr,
                &mut ptr_to_array_dims,
                &mut fptr_params,
                &mut fptr_variadic,
                &mut fptr_has_prototype,
                &mut fptr_inner_ptr_depth,
                &mut paren_ptr_total,
                &mut paren_star_quals,
                &mut outer_fn_returns,
            )
        } else if let TokenKind::Identifier(n) = self.peek() {
            let n = n.clone();
            self.advance();
            Some(n)
        } else {
            None
        };

        // Parse trailing array dimensions through the ONE shared grammar.
        // A function-pointer declarator with an OUTSIDE parameter list
        // (`(*p)(int)[4]`) cannot return an array (C11 6.7.6.3p1); the K&R
        // `(*(p)(int))[4]` has fptr_inner_ptr_depth == 0 and is a different,
        // legal derivation -- GCC 16.2 accepts it.
        // `(*p)(int)[4]` (group stars bound outside) and `(a)(void)[4]`
        // (a plain parenthesised name whose group already parsed the
        // parameter list) both declare a function returning an array. The
        // K&R `(*(p)(int))[4]` is excluded: its star group contributed a
        // leading pointer (`pointer_depth == 1`) and is a different, legal
        // derivation that GCC 16.2 accepts.
        let fn_returns_array = is_func_ptr
            && (fptr_inner_ptr_depth > 0 || (pointer_depth == 0 && fptr_params.is_some()));
        if fn_returns_array && matches!(self.peek(), TokenKind::LBracket) {
            self.emit_array_function_error(
                name.as_deref(),
                ArrayFunctionError::FunctionReturningArray,
            );
        }
        let derivation = if is_func_ptr {
            ArrayDerivation::Nested
        } else {
            // Dimensions already contributed by the parenthesised group are
            // part of this outermost derivation; only its FIRST `[` `]` may
            // carry `static`/qualifiers (C11 6.7.6.3p7).
            ArrayDerivation::Outermost {
                prior: array_dims.len() + ptr_to_array_dims.len(),
            }
        };
        array_dims.extend(self.parse_array_suffixes(derivation));

        // Trailing function parameter list means this parameter has function type,
        // which in C decays to a function pointer (C11 6.7.6.3p8).
        // E.g., `int f(union U callback(void))` → callback has type `union U (*)(void)`
        // Also handles abstract declarators: `void (Dat *)` → function taking Dat*, returning void
        if matches!(self.peek(), TokenKind::LParen) {
            // `int a[4](void)` is an array of functions (C11 6.7.6.3p1).
            // `int (*p[3])(void)` is legal and is consumed by the group.
            if !array_dims.is_empty() || !ptr_to_array_dims.is_empty() {
                self.emit_array_function_error(
                    name.as_deref(),
                    ArrayFunctionError::ArrayOfFunctions,
                );
            }
            is_func_ptr = true;
            // C11 6.7.6.3p8: `T *const p(int)` is a function-typed parameter
            // adjusted to a pointer to function. The leading stars and their
            // qualifiers describe the function's RETURN type (they are kept
            // in pointer_quals), NOT the parameter object; leaving the flag
            // set made `p = 0` a bogus "assignment of read-only parameter".
            if !had_paren_decl && pointer_depth > 0 {
                self.attrs.set_pointer_const(false);
            }
            let (fp_params, variadic, has_prototype) = self.parse_param_list();
            fptr_params = Some(fp_params);
            fptr_variadic = variadic;
            fptr_has_prototype = has_prototype;
        }

        // The last leading `*` qualifier names the parameter object itself
        // (`long *__seg_gs p`), which GCC rejects, ONLY when no parenthesized
        // pointer/function-pointer or trailing array/function layer makes that
        // leading `*` a pointee/return-type pointer (e.g. `int * __seg_gs (*p)[4]`
        // or `int * __seg_gs *p[4]`, where the parameter itself is ordinary).
        if !had_paren_decl && !is_func_ptr && array_dims.is_empty() {
            if let Some(&(object_space, _)) = star_quals.last() {
                if object_space != AddressSpace::Default {
                    self.emit_error(
                        format!(
                            "'{}' specified for parameter '{}'",
                            object_space,
                            name.as_deref().unwrap_or("")
                        ),
                        param_start,
                    );
                }
            }
        }

        // `int (*const p)(int)`: with no leading stars, the group's SINGLE
        // star is the parameter object itself, so its qualifier is top-level
        // const. Deeper nested groups keep the conservative path (their qual
        // order is not the object's), and `(*const (p)(int))` is excluded by
        // fptr_inner_ptr_depth == 0 -- there the star is a return pointer.
        if is_func_ptr
            && pointer_depth == 0
            && fptr_inner_ptr_depth == 1
            && paren_star_quals.len() == 1
        {
            self.attrs
                .set_pointer_const(paren_star_quals[0] & CVR_CONST != 0);
        }

        (
            name,
            pointer_depth,
            array_dims,
            is_func_ptr,
            ptr_to_array_dims,
            fptr_params,
            fptr_variadic,
            fptr_has_prototype,
            fptr_inner_ptr_depth,
            is_restrict,
            paren_ptr_total,
            star_quals,
            paren_star_quals,
            outer_fn_returns,
        )
    }

    /// `(*h[N])(params)` and `(*h[N])[M]` declare an ARRAY of pointers to
    /// function, or to array.  The array is the parameter's outermost
    /// derivation and is adjusted to a pointer to its element (C11
    /// 6.7.6.3p7), so the parameter is `(**h)(params)`, `(**h)[M]`: one more
    /// star in the group, binding from the outside like the written ones.
    /// Dropping the dimension instead typed `int (*h[])(struct S *)` as ONE
    /// function pointer: every caller's table was a constraint violation, and
    /// `h[i]` in the body was arithmetic on a function (Linux
    /// `nested_vmx_hardware_setup(kvm_vmx_exit_handlers)`).
    ///
    /// Called behind the group's `)`.  When the group is such an array, its
    /// dimensions are taken out of `dims`, the adjusted pointer's qualifiers
    /// (the ones written in the brackets) join `star_quals`, and they are
    /// returned with the first dimension for `restore_adjusted_group`: the
    /// parameter list parsed next resets both attributes.  The caller counts
    /// the adjusted array as one more star, outermost in the group.
    fn adjust_array_group(
        &mut self,
        is_func_ptr: bool,
        dims: &mut Vec<Option<Box<Expr>>>,
        star_quals: &mut Vec<u8>,
    ) -> Option<(u8, Option<Box<Expr>>)> {
        let derives_more = (!is_func_ptr && matches!(self.peek(), TokenKind::LParen))
            || (matches!(self.peek(), TokenKind::LBracket) && !self.is_c23_attr_start());
        if !derives_more || dims.is_empty() {
            return None;
        }
        if dims.len() > 1 {
            // A pointer to an array of such pointers has no encoding in
            // `ParamDecl`; say so instead of mistyping it.
            self.emit_error(
                "sorry, unimplemented: parameter declared as a multidimensional array \
                 of pointers to function or array"
                    .to_owned(),
                self.peek_span(),
            );
        }
        let cvr = self.attrs.param_adjusted_cvr;
        star_quals.push(cvr);
        let first = dims.swap_remove(0);
        dims.clear();
        Some((cvr, first))
    }

    /// The outermost array of a parenthesised group was adjusted to a pointer
    /// (`(*h[const n])(void)`): hand its qualifiers and its dimension to the
    /// parameter under construction.  Called after the group's own parameter
    /// list or pointee dimensions were parsed, because parsing those resets
    /// the per-parameter attributes.  `None`: the group was no such array.
    fn restore_adjusted_group(&mut self, group: Option<(u8, Option<Box<Expr>>)>) {
        if let Some((cvr, dim)) = group {
            self.attrs.param_adjusted_cvr = cvr;
            self.attrs.set_pointer_const(cvr & CVR_CONST != 0);
            self.attrs.param_group_array_dim = dim.map(|expr| *expr);
        }
    }

    /// True when a nested parenthesised group contributes ONLY plain pointer
    /// stars to its enclosing group.  Those stars bind OUTSIDE the enclosing
    /// group's own stars; any array dimension, function-pointer parameter
    /// list, pointer-to-array shape or outer function return means the nested
    /// declarator carries its own derived-type contract and must instead keep
    /// the rewind path.  Pure predicate: no parser state, no side effects,
    /// so every disjunct is independently unit-testable.
    fn nested_group_is_plain_stars(
        nested_is_func_ptr: bool,
        nested_array_dims: &[Option<Box<Expr>>],
        nested_ptr_to_array_dims: &[Option<Box<Expr>>],
        nested_paren_ptr_total: u32,
        nested_outer_fn_returns: &[(Vec<ParamDecl>, bool, bool, u32)],
        nested_fptr_params: &Option<Vec<ParamDecl>>,
        at_rparen: bool,
    ) -> bool {
        !nested_is_func_ptr
            && nested_array_dims.is_empty()
            && nested_ptr_to_array_dims.is_empty()
            && nested_paren_ptr_total == 0
            && nested_outer_fn_returns.is_empty()
            && nested_fptr_params.is_none()
            && at_rparen
    }

    /// Parse a run of `[N]` / `[]` / `[*]` suffixes and enforce 6.7.6.3p7 in
    /// ONE place.
    ///
    /// Four call sites used to carry four diverging copies of this loop (the
    /// outer suffix loop, the pointer-to-array loop, the abstract `([])` loop
    /// and the `(*a[])` loop). They disagreed about `[*]`, about `static [*]`,
    /// and about which dimension is outermost -- measurably producing both
    /// false accepts and false rejects against GCC 16.2 / Clang 23.1.4. One
    /// grammar, one constraint check, one place to set `param_adjusted_cvr`:
    /// the copies can no longer drift. `static [*]` is a separate constraint
    /// (6.7.6.2p4) and is diagnosed even in the outermost derivation.
    fn parse_array_suffixes(&mut self, derivation: ArrayDerivation) -> Vec<Option<Box<Expr>>> {
        let mut dims = Vec::new();
        while matches!(self.peek(), TokenKind::LBracket) && !self.is_c23_attr_start() {
            self.advance();
            let quals_start = self.pos;
            let quals = self.skip_array_qualifiers();
            // `skip_array_qualifiers` folds `static` into 0; recover it from
            // the consumed tokens so `[static 4]` is not mistaken for `[4]`.
            let has_static = self.tokens[quals_start..self.pos]
                .iter()
                .any(|tok| matches!(tok.kind, TokenKind::Static));
            let first =
                matches!(derivation, ArrayDerivation::Outermost { prior: 0 }) && dims.is_empty();
            let vla_star = matches!(self.peek(), TokenKind::Star)
                && self.pos + 1 < self.tokens.len()
                && matches!(self.tokens[self.pos + 1].kind, TokenKind::RBracket);
            // C11 6.7.6.3p7: `static` needs a size expression. This is a
            // constraint on the keyword itself, so it takes precedence over
            // the derivation-position check below and is diagnosed even in a
            // nested (non-parameter) derivation. Both oracles use this exact
            // wording; `[const]` with no size is legal and must stay legal.
            let empty_size = matches!(self.peek(), TokenKind::RBracket);
            if has_static && empty_size {
                self.emit_error(
                    "'static' may not be used without an array size".to_owned(),
                    self.peek_span(),
                );
            } else if has_static && vla_star {
                self.emit_error(
                    "'static' may not be used with an unspecified variable length array size"
                        .to_owned(),
                    self.peek_span(),
                );
            } else if (has_static || quals != 0) && !first {
                self.emit_error(
                    "static or type qualifiers in non-parameter array declarator".to_owned(),
                    self.peek_span(),
                );
            }
            if first {
                // The first dimension's qualifiers qualify the adjusted
                // pointer; `int a[const 4]` makes `a = 0` read-only.
                self.attrs.param_adjusted_cvr = quals;
            }
            if vla_star {
                self.advance(); // '*'
                dims.push(None);
                self.advance(); // ']'
            } else if matches!(self.peek(), TokenKind::RBracket) {
                dims.push(None);
                self.advance();
            } else {
                let dim_expr = self.parse_expr();
                dims.push(Some(Box::new(dim_expr)));
                self.expect(&TokenKind::RBracket);
            }
        }
        dims
    }

    /// Emit the exact GCC 16.2 / Clang 23.1.4 wording for a declarator that
    /// would be an array of functions or a function returning an array.
    /// Three call sites share it so their messages cannot drift, and it
    /// keeps `parse_paren_param_declarator` under the AUD-RATCHET-1 ceiling
    /// without re-baselining a single census metric.
    fn emit_array_function_error(&mut self, name: Option<&str>, kind: ArrayFunctionError) {
        let subject = name.unwrap_or("type name");
        let message = match kind {
            ArrayFunctionError::ArrayOfFunctions => {
                format!("declaration of '{subject}' as array of functions")
            }
            ArrayFunctionError::FunctionReturningArray => {
                format!("'{subject}' declared as function returning an array")
            }
        };
        self.emit_error(message, self.peek_span());
    }

    /// Consume a `(params)` suffix and record the function type it creates.
    /// Five branches of the declarator grammar used to repeat these five
    /// assignments verbatim; one helper keeps them from drifting and keeps
    /// `parse_paren_param_declarator` under the AUD-RATCHET-1 ceiling
    /// without re-baselining any metric.
    fn take_param_list(
        &mut self,
        is_func_ptr: &mut bool,
        fptr_params: &mut Option<Vec<ParamDecl>>,
        fptr_variadic: &mut bool,
        fptr_has_prototype: &mut bool,
    ) {
        *is_func_ptr = true;
        let (params, variadic, has_prototype) = self.parse_param_list();
        *fptr_params = Some(params);
        *fptr_variadic = variadic;
        *fptr_has_prototype = has_prototype;
    }

    /// Parse a parenthesized parameter declarator: (*name)(params), (name), etc.
    #[allow(clippy::too_many_arguments)]
    fn parse_paren_param_declarator(
        &mut self,
        pointer_depth: &mut u32,
        array_dims: &mut Vec<Option<Box<Expr>>>,
        is_func_ptr: &mut bool,
        ptr_to_array_dims: &mut Vec<Option<Box<Expr>>>,
        fptr_params: &mut Option<Vec<ParamDecl>>,
        fptr_variadic: &mut bool,
        fptr_has_prototype: &mut bool,
        fptr_inner_ptr_depth: &mut u32,
        paren_ptr_total: &mut u32,
        paren_star_quals: &mut Vec<u8>,
        outer_fn_returns: &mut Vec<(Vec<ParamDecl>, bool, bool, u32)>,
    ) -> Option<String> {
        let save = self.pos;
        self.advance(); // consume '('

        // Skip __attribute__ / __extension__ before pointer declarator
        // e.g. void foo(void (__attribute__((ms_abi)) *handler)(int))
        self.skip_gcc_extensions();

        if matches!(self.peek(), TokenKind::LBracket) && !self.is_c23_attr_start() {
            // Abstract array declarator in parens: ([4]) or ([])
            // E.g., `int f(int ([4]))` is equivalent to `int f(int *)`
            array_dims.extend(self.parse_array_suffixes(ArrayDerivation::Outermost { prior: 0 }));
            self.expect(&TokenKind::RParen);
            None
        } else if matches!(self.peek(), TokenKind::Star) {
            // Function pointer or pointer-to-array: (*name)(params) or (*name)[N]
            let mut inner_ptr_depth = 0u32;
            // The space written after the last inner `*` qualifies the object
            // being declared (`(*__seg_gs p)`), as in the outer `*` loop, and
            // is rejected below. The earlier stars' spaces qualify pointees.
            let mut object_space = AddressSpace::Default;
            let mut object_span = self.peek_span();
            loop {
                let star_span = self.peek_span();
                if !self.consume_if(&TokenKind::Star) {
                    break;
                }
                inner_ptr_depth += 1;
                if !self.enter_pointer_level(inner_ptr_depth, star_span) {
                    break;
                }
                let (space, cvr) = self.parse_param_star_quals();
                paren_star_quals.push(cvr);
                object_space = space;
                object_span = star_span;
                // Also skip __attribute__(...) after pointer qualifiers.
                // E.g., `void (*__attribute__((unused)) fp)(int)` is valid GNU C.
                self.skip_gcc_extensions();
            }
            let mut nested_group_name = None;
            if matches!(self.peek(), TokenKind::LParen) && self.is_paren_declarator() {
                let inner_save = self.pos;
                let inner_attrs = self.attrs.clone();
                let mut nested_ptr_depth = 0u32;
                let mut nested_array_dims = Vec::new();
                let mut nested_is_func_ptr = false;
                let mut nested_ptr_to_array_dims = Vec::new();
                let mut nested_fptr_params = None;
                let mut nested_fptr_variadic = false;
                let mut nested_fptr_has_prototype = false;
                let mut nested_inner_ptr_depth = 0u32;
                let mut nested_paren_ptr_total = 0u32;
                let mut nested_paren_star_quals = Vec::new();
                let mut nested_outer_fn_returns = Vec::new();
                let nested_name = self.parse_paren_param_declarator(
                    &mut nested_ptr_depth,
                    &mut nested_array_dims,
                    &mut nested_is_func_ptr,
                    &mut nested_ptr_to_array_dims,
                    &mut nested_fptr_params,
                    &mut nested_fptr_variadic,
                    &mut nested_fptr_has_prototype,
                    &mut nested_inner_ptr_depth,
                    &mut nested_paren_ptr_total,
                    &mut nested_paren_star_quals,
                    &mut nested_outer_fn_returns,
                );
                // `(* const (name)(params))` (991213-2.c): adopt the nested
                // group's own parameter list; see the regression gate.
                let mut rewind = false;
                let mut keep_nested_name = false;
                if nested_is_func_ptr
                    && nested_fptr_params.is_some()
                    && matches!(self.peek(), TokenKind::RParen)
                {
                    // Stars + quals bind to the RETURN type (C11 6.7.6.3p8).
                    self.attrs.set_pointer_const(false);
                    *pointer_depth += 1;
                    *is_func_ptr = true;
                    *fptr_params = nested_fptr_params.take();
                    *fptr_variadic = nested_fptr_variadic;
                    *fptr_has_prototype = nested_fptr_has_prototype;
                    *fptr_inner_ptr_depth = 0;
                    keep_nested_name = true;
                } else if nested_is_func_ptr && self.consume_if(&TokenKind::RParen) {
                    if matches!(self.peek(), TokenKind::LParen) {
                        let (ret_params, ret_variadic, ret_has_prototype) = self.parse_param_list();
                        outer_fn_returns.extend(nested_outer_fn_returns);
                        outer_fn_returns.push((
                            ret_params,
                            ret_variadic,
                            ret_has_prototype,
                            inner_ptr_depth.saturating_sub(1),
                        ));
                        *is_func_ptr = true;
                        *fptr_params = nested_fptr_params;
                        *fptr_variadic = nested_fptr_variadic;
                        *fptr_has_prototype = nested_fptr_has_prototype;
                        *fptr_inner_ptr_depth = nested_inner_ptr_depth;
                        *array_dims = nested_array_dims;
                        return nested_name;
                    }
                    rewind = true;
                }
                if !rewind && !keep_nested_name {
                    let plain_stars = Self::nested_group_is_plain_stars(
                        nested_is_func_ptr,
                        &nested_array_dims,
                        &nested_ptr_to_array_dims,
                        nested_paren_ptr_total,
                        &nested_outer_fn_returns,
                        &nested_fptr_params,
                        matches!(self.peek(), TokenKind::RParen),
                    );
                    if plain_stars {
                        inner_ptr_depth += nested_ptr_depth;
                        paren_star_quals.extend(nested_paren_star_quals);
                        keep_nested_name = true;
                    } else {
                        rewind = true;
                    }
                }
                if keep_nested_name {
                    nested_group_name = Some(nested_name);
                }
                if rewind {
                    self.pos = inner_save;
                    self.attrs = inner_attrs;
                }
            }
            let name = if let Some(nested_name) = nested_group_name {
                nested_name
            } else if let TokenKind::Identifier(n) = self.peek() {
                let n = n.clone();
                self.advance();
                Some(n)
            } else if matches!(self.peek(), TokenKind::LParen) {
                self.extract_paren_name()
            } else {
                None
            };
            // A parameter has automatic storage and cannot live in a named
            // space; GCC 14.2 rejects `void f(long (*__seg_gs p)[4])` and the
            // unnamed form. Same rule as the non-parenthesised declarator.
            self.check_param_group_space(name.as_deref(), object_space, object_span);
            *pointer_depth += inner_ptr_depth.saturating_sub(1);
            // Parse array dimensions inside parens: (*a[]) or (*a[N])
            // These represent "array of pointers" and need to be propagated
            // to the caller so array-to-pointer decay is properly applied.
            // E.g. int (*a[]) = array of ptr-to-int = int **a (after decay)
            let mut inner_array_dims =
                self.parse_array_suffixes(ArrayDerivation::Outermost { prior: 0 });
            self.expect(&TokenKind::RParen);
            let adjusted =
                self.adjust_array_group(*is_func_ptr, &mut inner_array_dims, paren_star_quals);
            let extra_star = u32::from(adjusted.is_some());
            inner_ptr_depth += extra_star;
            *pointer_depth += extra_star;
            if !inner_array_dims.is_empty() {
                // Array of pointers: (*a[]) or (*a[N])
                // The * gives one level of pointer, and the array dims are
                // propagated for the caller to apply array-to-pointer decay.
                // E.g. int (*a[]) → array_dims=[None], pointer_depth+=1 → int **a
                *pointer_depth += 1;
                *array_dims = inner_array_dims;
            } else if !*is_func_ptr && matches!(self.peek(), TokenKind::LParen) {
                // Function pointer: (*fp)(params) or (*fp[N])(params)
                *fptr_inner_ptr_depth = inner_ptr_depth;
                self.take_param_list(is_func_ptr, fptr_params, fptr_variadic, fptr_has_prototype);
                self.restore_adjusted_group(adjusted);
            } else if matches!(self.peek(), TokenKind::LBracket) && !self.is_c23_attr_start() {
                // Pointer-to-array: (*p)[N], (**p)[N]
                //
                // Every star counts: `(*p)[N]` has the syntax-marker star and
                // `(**p)[N]` has the marker plus one indirection level, and
                // BOTH bind to the array from the outside.  The caller builds
                // `Pointer^paren_ptr_total(Array^dims(base))`, which is why the
                // count is reported separately from `pointer_depth` (that one
                // keeps the leading stars, which bind to the base from the
                // inside).
                *paren_ptr_total = inner_ptr_depth;
                // These dimensions describe the POINTEE array, never the
                // parameter's outermost array derivation: `int (*a)[static 4]`
                // is a constraint violation. `[*]` is still legal here.
                ptr_to_array_dims.extend(self.parse_array_suffixes(ArrayDerivation::Nested));
                self.restore_adjusted_group(adjusted);
            } else if !*is_func_ptr {
                *pointer_depth += 1;
            }
            name
        } else if self.consume_if(&TokenKind::Caret) {
            // Block pointer (Apple extension)
            let name = if let TokenKind::Identifier(n) = self.peek() {
                let n = n.clone();
                self.advance();
                Some(n)
            } else {
                None
            };
            self.expect(&TokenKind::RParen);
            if matches!(self.peek(), TokenKind::LParen) {
                self.skip_balanced_parens();
            }
            name
        } else if let TokenKind::Identifier(_) = self.peek() {
            // Parenthesized name: (name), (name)(params), or (name(params))
            let name = if let TokenKind::Identifier(n) = self.peek() {
                let n = n.clone();
                self.advance();
                Some(n)
            } else {
                None
            };
            // Check for function parameter list INSIDE the outer parens:
            // E.g., `int (fn_op(void *, object, object))` where the parameter list
            // is inside the parenthesized declarator. This declares fn_op as having
            // function type `int(void *, object, object)` which decays to a function
            // pointer per C11 6.7.6.3p8.
            if matches!(self.peek(), TokenKind::LParen) {
                self.take_param_list(is_func_ptr, fptr_params, fptr_variadic, fptr_has_prototype);
            }
            // Array suffixes INSIDE the parens (`int (a[static 4])`) ARE the
            // parameter's outermost array derivation. Parse them with the
            // shared grammar so `static`, qualifiers, `[*]` and the adjusted
            // pointer's const all behave exactly as in the unparenthesised
            // spelling. The old `skip_array_dimensions()` after `)` silently
            // dropped the trailing suffixes, which made `int (a)[const 4]`
            // assignable and `int (a[4])` a syntax error.
            let prior = array_dims.len();
            array_dims.extend(self.parse_array_suffixes(ArrayDerivation::Outermost { prior }));
            self.expect(&TokenKind::RParen);
            // Trailing (params) outside the parens means function-type parameter decay.
            // E.g., `int (f)(int)` → f has function type, decays to function pointer.
            // Parse the param list to preserve function type information.
            if !*is_func_ptr && matches!(self.peek(), TokenKind::LParen) {
                // `int (a[4])(void)` is an array of functions, not a
                // function pointer parameter (C11 6.7.6.3p1).
                if !array_dims.is_empty() {
                    self.emit_array_function_error(
                        name.as_deref(),
                        ArrayFunctionError::ArrayOfFunctions,
                    );
                }
                self.take_param_list(is_func_ptr, fptr_params, fptr_variadic, fptr_has_prototype);
            }
            name
        } else if matches!(self.peek(), TokenKind::LParen) {
            // Nested parens: ((name)), ((*name)), ((name)(params)), or ((type))
            let inner_save = self.pos;
            let name = self.extract_paren_name();
            if name.is_some() {
                // Successfully extracted a name. Check for function param lists
                // inside the outer parens, e.g. ((fnc)(int)) or ((*fp)(int))
                self.skip_array_dimensions();
                // Trailing (params) inside outer parens means function pointer.
                // E.g., `int ((*f)(int))` or `int ((f)(int))`
                // Parse the param list to preserve function type information.
                if matches!(self.peek(), TokenKind::LParen) {
                    self.take_param_list(
                        is_func_ptr,
                        fptr_params,
                        fptr_variadic,
                        fptr_has_prototype,
                    );
                }
            } else {
                // extract_paren_name failed (e.g. ((int)) where inner content
                // is a type, not a name). Restore position and skip the inner
                // content as balanced parentheses.
                self.pos = inner_save;
                self.skip_balanced_parens();
            }
            self.expect(&TokenKind::RParen);
            // Also skip trailing suffixes after the outer parens
            self.skip_array_dimensions();
            // Trailing (params) after outer parens also means function type decay.
            // Parse the param list to preserve function type information.
            if matches!(self.peek(), TokenKind::LParen) {
                self.take_param_list(is_func_ptr, fptr_params, fptr_variadic, fptr_has_prototype);
            }
            name
        } else {
            self.pos = save;
            None
        }
    }

    /// Extract a name from nested parentheses: (name), ((name)), (*(name)), etc.
    pub(super) fn extract_paren_name(&mut self) -> Option<String> {
        if !matches!(self.peek(), TokenKind::LParen) {
            if let TokenKind::Identifier(n) = self.peek() {
                let n = n.clone();
                self.advance();
                return Some(n);
            }
            return None;
        }
        self.advance(); // consume '('
        if matches!(self.peek(), TokenKind::Star) {
            self.advance();
            self.skip_cv_qualifiers();
        }
        let name = if matches!(self.peek(), TokenKind::LParen) {
            self.extract_paren_name()
        } else if let TokenKind::Identifier(n) = self.peek() {
            let n = n.clone();
            self.advance();
            Some(n)
        } else {
            None
        };
        // A nested group may carry array suffixes before its `)`
        // (`int ((a[4]))`). Consume them here so the caller's `expect(RParen)`
        // sees the balanced close instead of a stray `]`.
        self.skip_array_dimensions();
        self.consume_if(&TokenKind::RParen);
        name
    }

    /// Parse one grammar level of an abstract declarator (`stars (inner)? suffixes*`),
    /// tracking cumulative pointer depth against `POINTER_DEPTH_BUDGET` and
    /// preserving `attrs.{parsing_const, parsing_volatile, parsing_address_space}`.
    pub(super) fn parse_abstract_declarator_level(
        &mut self,
        ptr_budget: &mut u32,
    ) -> AbstractDeclaratorLevel {
        let mut stars = Vec::new();
        loop {
            let star_span = self.peek_span();
            let is_caret =
                !matches!(self.peek(), TokenKind::Star) && matches!(self.peek(), TokenKind::Caret);
            if !self.consume_if(&TokenKind::Star) && !self.consume_if(&TokenKind::Caret) {
                break;
            }
            *ptr_budget += 1;
            if !self.enter_pointer_level(*ptr_budget, star_span) {
                break;
            }
            let saved_const = self.attrs.parsing_const();
            let saved_volatile = self.attrs.parsing_volatile();
            let saved_atomic = self.attrs.parsing_atomic();
            let saved_space = self.attrs.parsing_address_space;
            let saved_pointer_const = self.attrs.parsing_pointer_const();
            self.attrs.set_const(false);
            self.attrs.set_volatile(false);
            self.attrs.set_atomic(false);
            self.attrs.set_pointer_const(false);
            self.attrs.parsing_address_space = AddressSpace::Default;

            let q_start = self.pos;
            self.skip_cv_qualifiers();
            let restrict_bit = u8::from(
                self.tokens[q_start..self.pos]
                    .iter()
                    .any(|tok| matches!(tok.kind, TokenKind::Restrict)),
            ) << 2;
            // `skip_cv_qualifiers` records a star's `const` in
            // `pointer_const` (see its doc), not in the base-specifier
            // `const` flag: reading `parsing_const()` here silently dropped
            // every type-name `*const`, so `*(int *const *)p = 0` passed.
            // An `_Atomic` after the star set `volatile` for the access and
            // wrote none (see `parse_pointer_prefix`).
            let star_atomic = self.attrs.parsing_atomic();
            let star_written_volatile = self.attrs.parsing_volatile() && !star_atomic;
            let star_cvr = u8::from(self.attrs.parsing_pointer_const())
                | (u8::from(star_written_volatile) << 1)
                | restrict_bit
                | (u8::from(star_atomic) * CVR_ATOMIC);
            let star_space = self.attrs.parsing_address_space;

            self.attrs.set_const(saved_const);
            self.attrs.set_volatile(saved_volatile);
            self.attrs.set_atomic(saved_atomic);
            self.attrs.set_pointer_const(saved_pointer_const);
            self.attrs.parsing_address_space = saved_space;

            self.skip_gcc_extensions();
            if is_caret {
                // Apple block pointer inside type-name may optionally carry an unused name
                if matches!(self.peek(), TokenKind::Identifier(_)) {
                    self.advance();
                }
            }
            stars.push((star_space, star_cvr));
        }

        let core = self
            .try_parse_grouped_abstract_declarator(ptr_budget)
            .map(Box::new);

        let mut suffixes = Vec::new();
        let mut prev_suffix_is_function: Option<bool> = None;
        loop {
            match self.peek() {
                TokenKind::LBracket if !self.is_c23_attr_start() => {
                    let open_bracket = self.peek_span();
                    self.check_suffix_composition(
                        prev_suffix_is_function,
                        false,
                        None,
                        open_bracket,
                    );
                    prev_suffix_is_function = Some(false);
                    self.advance();
                    self.skip_array_qualifiers();
                    let size = if matches!(self.peek(), TokenKind::RBracket) {
                        None
                    } else if matches!(self.peek(), TokenKind::Star)
                        && self.pos + 1 < self.tokens.len()
                        && matches!(self.tokens[self.pos + 1].kind, TokenKind::RBracket)
                    {
                        self.advance();
                        None
                    } else {
                        Some(Box::new(self.parse_expr()))
                    };
                    self.expect_closing(&TokenKind::RBracket, open_bracket);
                    suffixes.push(AbstractDeclSuffix::Array(size));
                }
                TokenKind::LParen => {
                    // When no grouped core preceded `(`, distinguish a bare-function
                    // parameter list (`void (int)`, `int (void)`, `int ()`) from an
                    // expression call argument list (`(T(x))`) during speculative
                    // cast lookahead by requiring `)`, `...`, or a type specifier.
                    let save = self.pos;
                    let saved_attrs = self.attrs.clone();
                    self.advance();
                    let looks_like_param_list = core.is_some()
                        || matches!(self.peek(), TokenKind::RParen | TokenKind::Ellipsis)
                        || self.is_type_specifier();
                    self.pos = save;
                    self.attrs = saved_attrs;
                    if !looks_like_param_list {
                        break;
                    }
                    let open_paren = self.peek_span();
                    self.check_suffix_composition(prev_suffix_is_function, true, None, open_paren);
                    prev_suffix_is_function = Some(true);
                    let (params, variadic, has_prototype) = self.parse_param_list();
                    suffixes.push(AbstractDeclSuffix::Function(
                        params,
                        variadic,
                        has_prototype,
                        self.attrs.parsing_calling_convention,
                    ));
                }
                _ => break,
            }
        }

        AbstractDeclaratorLevel {
            stars,
            core,
            suffixes,
        }
    }

    /// Try to parse a parenthesized abstract declarator `( abstract-declarator )`
    /// as opposed to a function parameter list `( parameter-type-list )`.
    /// Restores parser position and attribute state if not a grouped abstract declarator.
    fn try_parse_grouped_abstract_declarator(
        &mut self,
        ptr_budget: &mut u32,
    ) -> Option<AbstractDeclaratorLevel> {
        if !matches!(self.peek(), TokenKind::LParen) {
            return None;
        }
        let open_span = self.peek_span();
        if !self.enter_record_frame(open_span) {
            return None;
        }
        let save_pos = self.pos;
        let save_attrs = self.attrs.clone();
        let save_budget = *ptr_budget;

        self.advance(); // consume '('
        self.skip_gcc_extensions();

        // A parameter list begins with `)`, `...`, or a declaration-specifier
        // (`void`, `int`, typedef name, qualifier, etc.), whereas a grouped
        // abstract declarator begins with `*`, `^`, `[`, or a nested grouped `(`.
        if matches!(self.peek(), TokenKind::RParen | TokenKind::Ellipsis)
            || self.is_type_specifier()
        {
            self.pos = save_pos;
            self.attrs = save_attrs;
            self.exit_parser_frame();
            return None;
        }

        let inner = self.parse_abstract_declarator_level(ptr_budget);
        if !inner.is_empty() && self.consume_if(&TokenKind::RParen) {
            self.exit_parser_frame();
            Some(inner)
        } else {
            self.pos = save_pos;
            self.attrs = save_attrs;
            *ptr_budget = save_budget;
            self.exit_parser_frame();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every disjunct of `nested_group_is_plain_stars` is load-bearing: a
    /// false positive silently drops a nested declarator's derived-type
    /// contract (the original `int (*(*p))[3]` bug), a false negative loses
    /// the pointer stars added by `(*(*p))`.  Each case pins one disjunct.
    fn plain(
        func_ptr: bool,
        dims: Vec<Option<Box<Expr>>>,
        ptr_dims: Vec<Option<Box<Expr>>>,
        paren_total: u32,
        returns: Vec<(Vec<ParamDecl>, bool, bool, u32)>,
        params: Option<Vec<ParamDecl>>,
        rparen: bool,
    ) -> bool {
        Parser::nested_group_is_plain_stars(
            func_ptr,
            &dims,
            &ptr_dims,
            paren_total,
            &returns,
            &params,
            rparen,
        )
    }

    #[test]
    fn plain_stars_accepts_the_empty_contract() {
        assert!(plain(false, vec![], vec![], 0, vec![], None, true));
    }

    #[test]
    fn plain_stars_rejects_a_nested_function_pointer() {
        assert!(!plain(true, vec![], vec![], 0, vec![], None, true));
    }

    #[test]
    fn plain_stars_rejects_nested_function_parameters() {
        assert!(!plain(false, vec![], vec![], 0, vec![], Some(vec![]), true));
    }

    #[test]
    fn plain_stars_rejects_nested_array_dimensions() {
        assert!(!plain(false, vec![None], vec![], 0, vec![], None, true));
    }

    #[test]
    fn plain_stars_rejects_pointer_to_array_dimensions() {
        assert!(!plain(false, vec![], vec![None], 0, vec![], None, true));
    }

    #[test]
    fn plain_stars_rejects_nested_pointer_star_qualifiers() {
        assert!(!plain(false, vec![], vec![], 1, vec![], None, true));
    }

    #[test]
    fn plain_stars_rejects_outer_function_returns() {
        assert!(!plain(
            false,
            vec![],
            vec![],
            0,
            vec![(vec![], false, false, 0)],
            None,
            true
        ));
    }

    #[test]
    fn plain_stars_requires_the_closing_paren() {
        assert!(!plain(false, vec![], vec![], 0, vec![], None, false));
    }
}

#[cfg(test)]
mod object_volatile_tests {
    //! Which declarations declare a volatile OBJECT.  The qualifier behind
    //! the declarator's last `*` is the object's, a parenthesised inner
    //! pointer is the object where there is one, and a qualifier in the
    //! specifiers qualifies a typedef'd type whole.
    use super::*;
    use crate::frontend::lexer::Lexer;

    fn object_volatile(source: &str) -> Vec<(String, bool)> {
        let mut parser = Parser::new(Lexer::new(source, 0).tokenize());
        let tu = parser.parse();
        assert_eq!(parser.error_count, 0, "{source}");
        tu.decls
            .iter()
            .filter_map(|d| match d {
                ExternalDecl::Declaration(decl) => Some(decl),
                _ => None,
            })
            .flat_map(|decl| &decl.declarators)
            .filter(|d| !d.name.is_empty())
            .map(|d| (d.name.clone(), d.attrs.object_volatile))
            .collect()
    }

    #[test]
    fn the_qualifier_of_the_pointer_object_is_read_wherever_it_is_written() {
        let found = object_volatile(
            "typedef int (*fn_t)(int);\n\
             typedef int *ip_t;\n\
             typedef volatile int *vpi_t;\n\
             typedef volatile fn_t vfn_t;\n\
             typedef volatile int vint;\n\
             int plain;\n\
             volatile int scalar;\n\
             vint through_typedef;\n\
             int *volatile pointer;\n\
             volatile int *to_volatile;\n\
             int *volatile *to_volatile_pointer;\n\
             int **volatile outer_star;\n\
             int (*volatile function)(int);\n\
             int (*plain_function)(int);\n\
             long (*volatile to_array)[4];\n\
             long (*plain_to_array)[4];\n\
             volatile fn_t typedef_before;\n\
             fn_t volatile typedef_after;\n\
             fn_t plain_typedef;\n\
             volatile ip_t data_typedef;\n\
             volatile fn_t *to_volatile_typedef;\n\
             vpi_t pointee_typedef;\n\
             volatile vpi_t both_before;\n\
             vpi_t volatile both_after;\n\
             vfn_t chained;\n\
             volatile fn_t first, second;\n\
             fn_t *volatile star_first, star_second;\n\
             volatile fn_t *pointer_first, plain_second;\n\
             volatile fn_t array[2];\n\
             vpi_t pointee_array[2];\n\
             int after_all;\n",
        );
        let expected = [
            ("fn_t", false),
            ("ip_t", false),
            // The pointee's qualifier is no qualifier of the pointer ...
            ("vpi_t", false),
            // ... and one beside a typedef name is the named type's.
            ("vfn_t", true),
            ("vint", true),
            ("plain", false),
            ("scalar", true),
            ("through_typedef", true),
            ("pointer", true),
            ("to_volatile", false),
            ("to_volatile_pointer", false),
            ("outer_star", true),
            // The parenthesised pointer is the object: its qualifier was
            // not read, and a volatile pointer to a function was plain.
            ("function", true),
            ("plain_function", false),
            ("to_array", true),
            ("plain_to_array", false),
            // `volatile fn_t f` is `int (*volatile f)(int)`.
            ("typedef_before", true),
            ("typedef_after", true),
            ("plain_typedef", false),
            ("data_typedef", true),
            ("to_volatile_typedef", false),
            // `typedef volatile int *vpi_t; vpi_t p;` is a plain pointer to
            // a volatile int: the base qualifier the typedef brings is not
            // one written beside its name.
            ("pointee_typedef", false),
            ("both_before", true),
            ("both_after", true),
            ("chained", true),
            // The specifiers' qualifier is every declarator's, a star's its
            // own declarator's.
            ("first", true),
            ("second", true),
            ("star_first", true),
            ("star_second", false),
            ("pointer_first", false),
            ("plain_second", true),
            // An array is no volatile object by this flag: its elements
            // are, which the base flag says.
            ("array", false),
            ("pointee_array", false),
            ("after_all", false),
        ];
        let expected: Vec<(String, bool)> = expected
            .iter()
            .map(|&(name, volatile)| (name.to_string(), volatile))
            .collect();
        assert_eq!(found, expected);
    }
}
