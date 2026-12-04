use crate::common::declaration_use::DeclarationUse;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::source::Span;
use crate::common::types::{AddressSpace, CType};

/// Information about a declared symbol.
#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: String,
    pub ty: CType,
    /// Explicit alignment from _Alignas or __attribute__((aligned(N))).
    /// Used by _Alignof(var) to return the correct alignment per C11 6.2.8p3.
    pub explicit_alignment: Option<usize>,
    /// Alignment of the declared type when the declaration's type specifier
    /// is a typedef carrying `__attribute__((aligned(N)))` — it REPLACES the
    /// natural alignment (may lower it), so `_Alignof(var)` reports it (GCC
    /// `DECL_ALIGN`). Mirrors `VarInfo::type_align` in the lowering.
    pub type_align: Option<usize>,
    /// Named address space of the *object* this symbol designates
    /// (`__seg_gs`/`__seg_fs`, the kernel's `__percpu`).
    ///
    /// The space is a property of the storage, not of the declared type, so a
    /// non-pointer object has nowhere to carry it in `ty` (and for a pointer
    /// object it would be ambiguous with the pointee's space). GCC keeps it on
    /// the object: for `static __seg_gs T v;` the type of `&v` is
    /// `__seg_gs T *`, and for `static __seg_gs T *p;` the type of `&p` is
    /// `__seg_gs T **` (measured with gcc 14.2: `T **b = &p;` is rejected
    /// while `T __seg_gs **c = &p;` is accepted). `&v` must reproduce that, or
    /// a per-CPU object cannot be passed to the `__percpu`-qualified
    /// parameter it belongs to (kernel/softirq.c: `&tasklet_vec`). Lowering
    /// already records the same fact (`VarInfo::address_space`); this field
    /// is what lets sema agree with it.
    pub address_space: AddressSpace,
}

/// A block-scope object tracked for `-Wunused-variable`.
#[derive(Debug, Clone)]
struct LocalObject {
    name: String,
    span: Span,
    suppress_warning: bool,
}

/// Diagnostic identity in C's ordinary-identifier namespace. Typedefs have no
/// expression symbol, but still participate in lexical shadow diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    Object,
    Parameter,
    Function,
    Typedef,
    Enumerator,
}

#[derive(Debug, Clone)]
pub struct BindingDiagnostics {
    pub span: Span,
    pub kind: BindingKind,
    pub linked: bool,
    pub use_attrs: DeclarationUse,
}

/// A scope in the symbol table.
#[derive(Debug)]
struct Scope {
    declarations: FxHashMap<String, BindingDiagnostics>,
    symbols: FxHashMap<String, Symbol>,
    /// Block-scope names declared `extern` in this scope: they denote an
    /// object with linkage (C11 6.2.2p4), like every file-scope object.
    linked: FxHashSet<String>,
    /// Block-scope or parameter objects without linkage and without `static`
    /// (C11 6.2.4p5): their address is not a link-time constant.
    automatic: FxHashSet<String>,
    /// Object declarations in source order, for deterministic unused warnings.
    local_objects: Vec<LocalObject>,
    /// Position of each tracked object in `local_objects`, local to this scope.
    /// Keep the vector for warning order and the index for declaration/use lookup.
    local_object_indices: FxHashMap<String, usize>,
    /// Names of local objects whose visible binding was referenced.
    used_local_objects: FxHashSet<String>,
    /// Per-level value reads: level 2 excludes discarded ++/--, level 3
    /// additionally excludes discarded compound assignments (GCC 16.2).
    local_value_reads: FxHashMap<String, [usize; 3]>,
    written_local_objects: FxHashSet<String>,
    /// Const-qualified objects whose initializer is a constant expression.
    /// GCC folds their value in constant contexts (`const int c = 5;
    /// static int v = c;` is accepted); their address is still not constant
    /// unless the object has static storage.
    folded: FxHashSet<String>,
    /// Objects whose type's base specifier is `const` (see
    /// `common::qualifiers`).
    const_base: FxHashSet<String>,
    /// CVR bits of each POINTER LEVEL of an object's type, in level order
    /// (`[0]` is the level closest to the base type). `CType` erases
    /// qualifiers, so a middle level's `const` (`int *const *p`) exists only
    /// here; `pointee_readonly` consults it to reject `*p = 0`.
    pointer_quals: FxHashMap<String, Vec<u8>>,
    /// The complete CVR bits of an object's own type, recorded only when
    /// exactly known: a non-pointer object or an array of non-pointers
    /// (whose elements carry them). `&x` and an array's decay produce a
    /// pointer whose pointee is qualified by exactly these.
    object_cvr: FxHashMap<String, u8>,
    /// Objects whose own (top-level) type is `const`: the declaration's
    /// `const` with no pointer star (`const int x`), or the `const` on the
    /// star closest to the name (`int *const p`). This is exactly the
    /// qualifier C11 6.5.16p1 consults for assignment and `++`/`--`
    /// (unlike `const_base`, which for a pointer object records its
    /// POINTEE's constness).
    top_const: FxHashSet<String>,
    /// Function parameters, so read-only diagnostics can say GCC's
    /// `read-only parameter 'p'` instead of `read-only variable 'p'`.
    parameters: FxHashSet<String>,
    /// The written alias naming an object's base type when that base is a
    /// typedef (`CI a[1]` under `typedef const int CI;`): GCC's
    /// `*(const CI *)&a` keeps the ALIAS name, which `CType` erases.
    written_type_names: FxHashMap<String, String>,
    /// Objects whose type's base specifier is `volatile`. The twin of
    /// `const_base` for GCC's read-only location spelling
    /// (`*(const volatile int *)&a`).
    volatile_base: FxHashSet<String>,
    /// The value of a folded const object, converted to its type, so that
    /// `int a = cc;` can be evaluated for `const int cc = 5;`.
    folded_values: FxHashMap<String, FoldedValue>,
    /// Enumeration constants declared in this scope: a block-scope object of
    /// the same name hides one (`enum { A = 1 }; void f(void) { int A; }`).
    enumerators: FxHashSet<String>,
    /// C23 `constexpr` objects declared in this scope: named constants
    /// (6.6p7), usable in integer constant expressions (6.6p8).
    constexpr_objects: FxHashSet<String>,
    /// The scalar members of `constexpr` structure and union objects, by
    /// object name and member path (`.a.b`), converted to the member type:
    /// `s.a.b` is a named constant too (6.6p7).
    constexpr_members: FxHashMap<(String, String), FoldedValue>,
}

/// The value of a folded const object (see `Scope::folded_values`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FoldedValue {
    /// An integer object, converted to its type and sign-extended to 64 bits.
    Int(i64),
    /// A `float` or `double` object, rounded to its type (a `float` value is
    /// exactly representable as an `f64`).
    Float(f64),
    /// A `long double` object: the nearest `f64` and the exact binary128
    /// image, rounded to the target's long double (as `IrConst::LongDouble`).
    LongDouble(f64, [u8; 16]),
}

impl FoldedValue {
    /// The folded value as an IR constant.
    pub fn to_ir_const(self) -> crate::ir::reexports::IrConst {
        use crate::ir::reexports::IrConst;
        match self {
            FoldedValue::Int(v) => IrConst::I64(v),
            FoldedValue::Float(v) => IrConst::F64(v),
            FoldedValue::LongDouble(v, bytes) => IrConst::LongDouble(v, bytes),
        }
    }
}

impl Scope {
    fn new() -> Self {
        Self {
            declarations: FxHashMap::default(),
            symbols: FxHashMap::default(),
            linked: FxHashSet::default(),
            automatic: FxHashSet::default(),
            local_objects: Vec::new(),
            local_object_indices: FxHashMap::default(),
            used_local_objects: FxHashSet::default(),
            local_value_reads: FxHashMap::default(),
            written_local_objects: FxHashSet::default(),
            folded: FxHashSet::default(),
            constexpr_objects: FxHashSet::default(),
            constexpr_members: FxHashMap::default(),
            const_base: FxHashSet::default(),
            top_const: FxHashSet::default(),
            parameters: FxHashSet::default(),
            written_type_names: FxHashMap::default(),
            volatile_base: FxHashSet::default(),
            pointer_quals: FxHashMap::default(),
            object_cvr: FxHashMap::default(),
            folded_values: FxHashMap::default(),
            enumerators: FxHashSet::default(),
        }
    }
}

/// Scoped symbol table supporting nested lexical scopes.
#[derive(Debug)]
pub struct SymbolTable {
    scopes: Vec<Scope>,
    /// Linkage outlives a block-scope extern declaration. Keep its diagnostic
    /// contract even after that scope closes, without exporting the NAME.
    linked_declaration_attrs: FxHashMap<String, DeclarationUse>,
}

impl SymbolTable {
    pub fn new() -> Self {
        Self {
            scopes: vec![Scope::new()],
            linked_declaration_attrs: FxHashMap::default(),
        }
    }

    pub fn push_scope(&mut self) {
        self.scopes.push(Scope::new());
    }

    /// Pop one block scope, returning whether a scope was removed.
    /// File scope is permanent; an unbalanced caller gets `false` without
    /// corrupting all subsequent name resolution.
    pub fn pop_scope(&mut self) -> bool {
        if self.scopes.len() <= 1 {
            return false;
        }
        self.scopes.pop();
        true
    }

    pub fn declare(&mut self, mut symbol: Symbol) {
        if let Some(scope) = self.scopes.last_mut() {
            // Diagnostics can be registered before or after the symbol. A
            // redeclaration must not erase its entity's already-merged type
            // contracts when it replaces the visible prototype.
            if let Some(binding) = scope.declarations.get(&symbol.name) {
                symbol
                    .ty
                    .apply_callable_attributes(&binding.use_attrs.callable_attributes());
            }
            scope.symbols.insert(symbol.name.clone(), symbol);
        }
    }

    /// Record an ordinary-namespace declaration. Linked redeclarations share
    /// contracts across lexical scopes; local shadows inherit nothing. No
    /// expression lookup consults the linkage map, so a block extern does not
    /// become visible outside its block merely because its attributes survive.
    pub fn declare_diagnostics(&mut self, name: &str, mut info: BindingDiagnostics) {
        let last = self.scopes.len() - 1;
        if info.linked {
            let attrs = self
                .linked_declaration_attrs
                .entry(name.to_owned())
                .or_default();
            attrs.merge(&info.use_attrs);
            info.use_attrs = attrs.clone();
            // Already-visible declarations of the same entity see the new
            // attribute too. Never update a same-named automatic or typedef.
            for scope in &mut self.scopes {
                if let Some(prior) = scope.declarations.get_mut(name)
                    && prior.linked
                {
                    prior.use_attrs = attrs.clone();
                    if let Some(symbol) = scope.symbols.get_mut(name) {
                        symbol
                            .ty
                            .apply_callable_attributes(&attrs.callable_attributes());
                    }
                }
            }
        } else if let Some(prior) = self.scopes[last].declarations.get(name) {
            let mut attrs = prior.use_attrs.clone();
            attrs.merge(&info.use_attrs);
            info.use_attrs = attrs;
        }
        self.scopes[last].declarations.insert(name.to_owned(), info);
    }

    /// Visible binding and its scope depth, stopping at *any* nearer binding,
    /// including ones without diagnostic metadata (compiler-provided names).
    pub fn diagnostic_binding(&self, name: &str) -> Option<(usize, &BindingDiagnostics)> {
        self.scopes
            .iter()
            .enumerate()
            .rev()
            .find(|(_, scope)| {
                scope.symbols.contains_key(name) || scope.declarations.contains_key(name)
            })
            .and_then(|(depth, scope)| scope.declarations.get(name).map(|info| (depth, info)))
    }

    pub fn lookup_mut(&mut self, name: &str) -> Option<&mut Symbol> {
        self.scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.symbols.get_mut(name))
    }

    pub fn lookup(&self, name: &str) -> Option<&Symbol> {
        self.lookup_ordinary(name).map(|(symbol, _)| symbol)
    }

    /// The innermost visible declaration of `name` and whether it is an
    /// enumeration constant. Enumerators share C's ordinary-identifier
    /// namespace with objects, functions and typedefs (C11 6.2.3), so the
    /// innermost declaration decides which one a use denotes; sema keeps the
    /// enumerator's value in `TypeContext::enum_constants`, and this flag is
    /// what selects it. One scope walk, and no invariant tying this table's
    /// scope depth to another structure's.
    pub fn lookup_ordinary(&self, name: &str) -> Option<(&Symbol, bool)> {
        self.scopes.iter().rev().find_map(|scope| {
            scope
                .symbols
                .get(name)
                .map(|symbol| (symbol, scope.enumerators.contains(name)))
        })
    }

    /// Look up a declaration in this scope only. A nested function definition
    /// may refine its own forward declaration, not an outer function it hides.
    pub fn lookup_current(&self, name: &str) -> Option<&Symbol> {
        self.scopes.last()?.symbols.get(name)
    }

    /// Whether declarations are currently at file scope.
    pub fn at_file_scope(&self) -> bool {
        self.scopes.len() <= 1
    }

    /// Record that the innermost scope's `name` was declared `extern` and so
    /// denotes an object with linkage.
    pub fn mark_linked(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.linked.insert(name.to_string());
        }
    }

    /// Record that the innermost scope's `name` is an automatic object.
    pub fn mark_automatic(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.automatic.insert(name.to_string());
        }
    }

    /// Track a non-linkage block object for `-Wunused-variable`. A repeated
    /// compatible declaration in the same scope keeps one warning record.
    pub fn mark_local_object(&mut self, name: &str, span: Span, suppress_warning: bool) {
        if let Some(scope) = self.scopes.last_mut() {
            if let Some(&index) = scope.local_object_indices.get(name) {
                scope.local_objects[index].suppress_warning |= suppress_warning;
            } else {
                scope
                    .local_object_indices
                    .insert(name.to_string(), scope.local_objects.len());
                scope.local_objects.push(LocalObject {
                    name: name.to_string(),
                    span,
                    suppress_warning,
                });
            }
        }
    }

    /// Mark the innermost visible declaration used, respecting shadowing.
    /// Only tracked block objects contribute to `-Wunused-variable`.
    pub fn mark_used(&mut self, name: &str) {
        for scope in self.scopes.iter_mut().rev() {
            if scope.symbols.contains_key(name) {
                if scope.local_object_indices.contains_key(name) {
                    scope.used_local_objects.insert(name.to_string());
                    for count in scope.local_value_reads.entry(name.to_string()).or_default() {
                        *count += 1;
                    }
                }
                // A parameter, typedef, function, or enum constant can hide
                // an outer tracked object, so never continue past this binding.
                break;
            }
        }
    }

    /// An lvalue reference was counted by normal expression analysis. Remove
    /// just that reference at the relevant levels, retaining other reads in
    /// an index expression (a[a[0]]), and respecting shadowing. File-scope
    /// writes are references for GCC's separate unused-global diagnostic.
    pub fn mark_write_only(&mut self, name: &str, minimum_level: u8) {
        for (index, scope) in self.scopes.iter_mut().enumerate().rev() {
            if !scope.symbols.contains_key(name) {
                continue;
            }
            if index != 0 && scope.local_object_indices.contains_key(name) {
                scope.written_local_objects.insert(name.to_string());
                if let Some(reads) = scope.local_value_reads.get_mut(name) {
                    for count in &mut reads[usize::from(minimum_level - 1)..] {
                        *count = count.saturating_sub(1);
                    }
                }
            }
            break;
        }
    }

    /// Unused objects in declaration order. The optional level distinguishes
    /// a truly unreferenced declaration from a referenced, write-only object.
    pub fn unused_local_objects(&self) -> Vec<(String, Span, Option<u8>)> {
        let Some(scope) = self.scopes.last() else {
            return Vec::new();
        };
        scope
            .local_objects
            .iter()
            .filter_map(|object| {
                if object.suppress_warning {
                    return None;
                }
                if !scope.used_local_objects.contains(&object.name) {
                    return Some((object.name.clone(), object.span, None));
                }
                if scope.written_local_objects.contains(&object.name) {
                    let reads = scope.local_value_reads.get(&object.name)?;
                    let level = reads.iter().position(|&count| count == 0)? as u8 + 1;
                    return Some((object.name.clone(), object.span, Some(level)));
                }
                None
            })
            .collect()
    }

    /// Record that the innermost scope's const-qualified `name` has a
    /// constant initializer, so its value may be folded (see `Scope::folded`).
    /// `value` is the converted value of an integer object, when it is known.
    pub fn mark_folded(&mut self, name: &str, value: Option<FoldedValue>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.folded.insert(name.to_string());
            if let Some(v) = value {
                scope.folded_values.insert(name.to_string(), v);
            }
        }
    }

    /// Record that the innermost scope's `name` is a `constexpr` object, with
    /// the values of its scalar members (path, value).
    pub fn mark_constexpr(&mut self, name: &str, members: Vec<(String, FoldedValue)>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.constexpr_objects.insert(name.to_string());
            for (path, value) in members {
                scope
                    .constexpr_members
                    .insert((name.to_string(), path), value);
            }
        }
    }

    /// Whether the innermost visible declaration of `name` is a `constexpr`
    /// object.
    pub fn is_constexpr(&self, name: &str) -> bool {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .is_some_and(|scope| scope.constexpr_objects.contains(name))
    }

    /// The value of member `path` (`.a.b`) of the `constexpr` object the
    /// innermost visible declaration of `name` denotes.
    pub fn constexpr_member(&self, name: &str, path: &str) -> Option<FoldedValue> {
        let scope = self
            .scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))?;
        scope
            .constexpr_members
            .get(&(name.to_string(), path.to_string()))
            .copied()
    }

    /// All folded scalar `(path, value)` entries recorded on the `constexpr`
    /// object `name` in its defining scope.
    pub fn constexpr_members_of(&self, name: &str) -> Vec<(String, FoldedValue)> {
        let Some(scope) = self
            .scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
        else {
            return Vec::new();
        };
        scope
            .constexpr_members
            .iter()
            .filter(|((obj_name, _), _)| obj_name == name)
            .map(|((_, path), &val)| (path.clone(), val))
            .collect()
    }

    /// Record that the innermost scope's `name` is an enumeration constant.
    pub fn mark_enumerator(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.enumerators.insert(name.to_string());
        }
    }

    /// Whether the innermost visible declaration of `name` is an enumeration
    /// constant, i.e. no object, function or typedef of that name hides it.
    pub fn is_enumerator(&self, name: &str) -> bool {
        self.lookup_ordinary(name)
            .is_some_and(|(_, enumerator)| enumerator)
    }

    /// Whether the innermost visible declaration of `name` is an automatic
    /// object. Enumerators, functions and typedefs are never recorded, so
    /// they answer `false`.
    pub fn is_automatic_object(&self, name: &str) -> bool {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .is_some_and(|scope| scope.automatic.contains(name))
    }

    /// The scope index (0 = file scope) of the innermost visible declaration
    /// of `name` when that declaration is an automatic object or parameter.
    pub fn automatic_object_scope(&self, name: &str) -> Option<usize> {
        let (index, scope) = self
            .scopes
            .iter()
            .enumerate()
            .rev()
            .find(|(_, scope)| scope.symbols.contains_key(name))?;
        scope.automatic.contains(name).then_some(index)
    }

    /// The index the next pushed scope will have; the innermost scope's
    /// index is `depth() - 1`.
    pub fn depth(&self) -> usize {
        self.scopes.len()
    }

    /// Record that the innermost scope's object `name` has a `const` base
    /// specifier (see `common::qualifiers`).
    pub fn mark_const_base(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.const_base.insert(name.to_string());
        }
    }

    /// Whether the innermost visible declaration of `name` is an object with
    /// a `const` base specifier (see `mark_const_base`).
    pub fn is_const_base(&self, name: &str) -> bool {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .is_some_and(|scope| scope.const_base.contains(name))
    }

    /// Record the per-pointer-level CVR bits of the object `name` declared in
    /// the innermost scope. Levels the declaration did not spell keep bit 0.
    pub fn mark_pointer_quals(&mut self, name: &str, quals: Vec<u8>) {
        if let Some(scope) = self.scopes.last_mut() {
            if !quals.iter().all(|&q| q == 0) {
                scope.pointer_quals.insert(name.to_string(), quals);
            }
        }
    }

    /// Per-pointer-level CVR bits of the innermost visible declaration of
    /// `name`, or `None` when no level carried a qualifier (or the name is not
    /// a pointer object). Index `L-1` describes pointer level `L`.
    pub fn pointer_quals(&self, name: &str) -> Option<&[u8]> {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .and_then(|scope| scope.pointer_quals.get(name))
            .map(Vec::as_slice)
    }

    /// Record `name` as a function parameter (GCC's read-only wording
    /// distinguishes parameters from ordinary variables).
    pub fn mark_parameter(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.parameters.insert(name.to_string());
        }
    }

    /// Whether the innermost visible declaration of `name` is a function
    /// parameter (see [`Self::mark_parameter`]).
    pub fn is_parameter(&self, name: &str) -> bool {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .is_some_and(|scope| scope.parameters.contains(name))
    }

    /// Record the alias that names `name`'s base type (GCC keeps typedef
    /// names in `read-only location` spellings).
    pub fn mark_written_type_name(&mut self, name: &str, alias: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope
                .written_type_names
                .insert(name.to_string(), alias.to_string());
        }
    }

    /// The written alias of `name`'s base type, when it is a typedef.
    pub fn written_type_name(&self, name: &str) -> Option<&str> {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .and_then(|scope| scope.written_type_names.get(name))
            .map(String::as_str)
    }

    /// Record that `name`'s base specifier is `volatile` (see
    /// [`Self::mark_const_base`]).
    pub fn mark_volatile_base(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.volatile_base.insert(name.to_string());
        }
    }

    /// Whether the innermost visible declaration of `name` has a `volatile`
    /// base specifier.
    pub fn is_volatile_base(&self, name: &str) -> bool {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .is_some_and(|scope| scope.volatile_base.contains(name))
    }

    /// Record (or, with `None`, forget) the innermost scope's object
    /// `name`'s complete own qualifiers (see the `object_cvr` field on
    /// `Scope`). A redeclaration replaces the earlier record.
    pub fn mark_object_cvr(&mut self, name: &str, cvr: Option<u8>) {
        if let Some(scope) = self.scopes.last_mut() {
            match cvr {
                Some(cvr) => {
                    scope.object_cvr.insert(name.to_string(), cvr);
                }
                None => {
                    scope.object_cvr.remove(name);
                }
            }
        }
    }

    /// The complete own qualifiers of the innermost visible declaration of
    /// `name`, if recorded (see `mark_object_cvr`).
    pub fn object_cvr(&self, name: &str) -> Option<u8> {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .and_then(|scope| scope.object_cvr.get(name).copied())
    }

    /// Record that the innermost scope's object `name` has a top-level
    /// `const` (see the `top_const` field on `Scope`).
    pub fn mark_top_const(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.top_const.insert(name.to_string());
        }
    }

    /// Whether the innermost visible declaration of `name` is an object
    /// whose own type is `const` (see `mark_top_const`).
    pub fn is_top_const(&self, name: &str) -> bool {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .is_some_and(|scope| scope.top_const.contains(name))
    }

    /// Whether the innermost visible declaration of `name` is a const object
    /// whose value folds (see `mark_folded`).
    pub fn is_folded(&self, name: &str) -> bool {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .is_some_and(|scope| scope.folded.contains(name))
    }

    /// The folded value of the innermost visible declaration of `name`, if it
    /// is a folded integer const object (see `mark_folded`).
    pub fn folded_value(&self, name: &str) -> Option<FoldedValue> {
        self.scopes
            .iter()
            .rev()
            .find(|scope| scope.symbols.contains_key(name))
            .and_then(|scope| scope.folded_values.get(name).copied())
    }

    /// The innermost visible declaration of `name`, but only if it denotes an
    /// object with linkage: a file-scope declaration, or a block-scope one
    /// marked by `mark_linked`.  A visible block-scope object without linkage
    /// (an `auto`/`static` local) yields `None`: a new `extern` declaration
    /// then refers to a different object (C11 6.2.2p4) and does not
    /// inherit its type (6.2.7p4).
    pub fn lookup_linked(&self, name: &str) -> Option<&Symbol> {
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            if let Some(sym) = scope.symbols.get(name) {
                return (depth == 0 || scope.linked.contains(name)).then_some(sym);
            }
        }
        None
    }

    /// The depth of the scope that binds `name`, or `None` when nothing does.
    /// Depth 0 is file scope.
    ///
    /// `lookup` reports *what* the name means but not *where* it was bound, and
    /// C11 6.2.1p4 makes those two different questions: a block-scope
    /// declaration of the same basename denotes a different entity, so a caller
    /// that must not answer a scoped query from the file-scope record needs the
    /// depth.  Keep it a distinct query rather than folding it into `lookup`:
    /// every other consumer wants the symbol, not its scope.
    pub fn lookup_depth(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(depth, scope)| scope.symbols.contains_key(name).then_some(depth))
    }

    /// Look up only file-scope storage. Constant-expression queries need to
    /// distinguish a global object (which cannot become a compile-time value
    /// through caller specialization) from a parameter/local that may become
    /// constant after inlining.
    pub fn lookup_global(&self, name: &str) -> Option<&Symbol> {
        self.scopes.first()?.symbols.get(name)
    }
}

impl Default for SymbolTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod binding_depth_tests {
    use super::{Symbol, SymbolTable};
    use crate::common::source::Span;
    use crate::common::types::{AddressSpace, CType, FunctionType};

    fn fn_sym(name: &str) -> Symbol {
        Symbol {
            name: name.to_string(),
            ty: CType::Function(Box::new(FunctionType {
                diagnostics: None,
                calling_convention: crate::common::types::CallingConvention::Default,
                return_type: CType::Int,
                params: Vec::new(),
                variadic: false,
                has_prototype: true,
            })),
            explicit_alignment: None,
            type_align: None,
            // A test that builds a `Symbol` by literal has to spell every field, and that is
            // the point: this fixture is about *bindings*, so the address space
            // it names is `Default`, written rather than defaulted-with-`..`.
            address_space: AddressSpace::Default,
        }
    }

    /// `lookup_depth` is what lets a scoped query refuse the file-scope record.
    /// Depth 0 is file scope; a shadowed name reports a positive depth even
    /// though `lookup` returns the same *shape* of symbol either way.
    #[test]
    fn depth_distinguishes_the_file_binding_from_a_shadow() {
        let mut table = SymbolTable::new();
        assert_eq!(table.lookup_depth("f"), None, "nothing declared yet");
        table.declare(fn_sym("f"));
        assert_eq!(table.lookup_depth("f"), Some(0), "file scope is depth 0");
        table.push_scope();
        assert_eq!(
            table.lookup_depth("f"),
            Some(0),
            "an inner scope that binds nothing keeps the file binding"
        );
        table.declare(fn_sym("f"));
        assert_eq!(
            table.lookup_depth("f"),
            Some(1),
            "a block-scope declaration of the same basename is a distinct entity"
        );
        table.pop_scope();
        assert_eq!(
            table.lookup_depth("f"),
            Some(0),
            "and it stops at the scope end"
        );
    }

    #[test]
    fn tracked_objects_keep_order_first_span_and_scope_local_index() {
        let mut table = SymbolTable::new();
        table.push_scope();
        for (name, offset) in [("alpha", 10), ("beta", 20), ("gamma", 30)] {
            table.declare(fn_sym(name));
            table.mark_local_object(name, Span::new(offset, offset + 1, 0), false);
        }
        // A redeclaration must not change the original span or order; warning
        // suppression is cumulative even if a later declaration omits it.
        table.mark_local_object("beta", Span::new(99, 100, 0), true);
        table.mark_local_object("beta", Span::new(101, 102, 0), false);
        let scope = table.scopes.last().unwrap();
        assert_eq!(scope.local_object_indices.len(), 3);
        for (index, object) in scope.local_objects.iter().enumerate() {
            assert_eq!(scope.local_object_indices.get(&object.name), Some(&index));
        }
        assert_eq!(
            table.unused_local_objects(),
            vec![
                ("alpha".into(), Span::new(10, 11, 0), None),
                ("gamma".into(), Span::new(30, 31, 0), None),
            ]
        );
        table.push_scope();
        table.declare(fn_sym("alpha"));
        table.mark_local_object("alpha", Span::new(40, 41, 0), false);
        table.mark_used("alpha");
        table.mark_write_only("alpha", 2);
        assert_eq!(
            table.unused_local_objects(),
            vec![("alpha".into(), Span::new(40, 41, 0), Some(2))]
        );
        table.pop_scope();
        assert_eq!(
            table.unused_local_objects(),
            vec![
                ("alpha".into(), Span::new(10, 11, 0), None),
                ("gamma".into(), Span::new(30, 31, 0), None),
            ]
        );
        // A visible untracked inner binding must not mark the outer one used.
        table.push_scope();
        table.declare(fn_sym("alpha"));
        table.mark_used("alpha");
        table.pop_scope();
        assert_eq!(table.unused_local_objects()[0].0, "alpha");
    }

    #[test]
    fn unbalanced_pop_never_destroys_file_scope() {
        let mut table = SymbolTable::new();
        table.declare(fn_sym("before"));
        assert!(!table.pop_scope());
        assert_eq!(table.lookup_depth("before"), Some(0));
        table.declare(fn_sym("after"));
        assert_eq!(table.lookup_depth("after"), Some(0));
    }
}

#[cfg(test)]
mod declaration_diagnostic_tests {
    use super::*;

    fn info(linked: bool, deprecated: bool) -> BindingDiagnostics {
        BindingDiagnostics {
            kind: BindingKind::Object,
            linked,
            span: Span::new(1, 2, 0),
            use_attrs: DeclarationUse {
                deprecated: deprecated.then(|| "message".into()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn linkage_merges_across_scopes_without_exporting_a_name_or_tainting_shadows() {
        let mut table = SymbolTable::new();
        table.declare_diagnostics("global", info(true, false));
        table.push_scope();
        table.declare_diagnostics("global", info(false, false));
        table.push_scope();
        table.declare_diagnostics("global", info(true, true));
        table.declare_diagnostics("hidden", info(true, true));
        assert!(
            table
                .diagnostic_binding("global")
                .unwrap()
                .1
                .use_attrs
                .deprecated
                .is_some()
        );
        table.pop_scope();
        assert!(
            table
                .diagnostic_binding("global")
                .unwrap()
                .1
                .use_attrs
                .deprecated
                .is_none()
        );
        assert!(table.diagnostic_binding("hidden").is_none());
        table.pop_scope();
        assert!(
            table
                .diagnostic_binding("global")
                .unwrap()
                .1
                .use_attrs
                .deprecated
                .is_some()
        );
        table.declare_diagnostics("hidden", info(true, false));
        assert!(
            table
                .diagnostic_binding("hidden")
                .unwrap()
                .1
                .use_attrs
                .deprecated
                .is_some()
        );
    }

    #[test]
    fn metadata_less_local_symbol_stops_attribute_lookup() {
        let mut table = SymbolTable::new();
        table.declare_diagnostics("x", info(true, true));
        table.push_scope();
        table.declare(Symbol {
            name: "x".into(),
            ty: CType::Int,
            explicit_alignment: None,
            type_align: None,
            address_space: AddressSpace::Default,
        });
        assert!(table.diagnostic_binding("x").is_none());
        table.pop_scope();
        assert!(table.diagnostic_binding("x").is_some());
    }
}
