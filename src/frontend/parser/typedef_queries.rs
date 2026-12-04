//! Small parser-only typedef facts. The complete type stays in the AST for
//! sema; copying a record definition here is both unnecessary (its size is
//! deferred) and unbounded recursion before sema's record-depth guard.
use super::ast::{DerivedDeclarator, Expr, TypeSpecifier};
use super::parse::Parser;

/// No owned AST, alias chain, or record identity: these are only the answers
/// needed by parser-side attribute queries. `None` means defer to sema, never
/// guess a scalar width. Capture them at declaration time so shadowing cannot
/// change what an earlier typedef denoted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct TypedefQuery {
    pub size: Option<usize>,
    pub vector_element_size: Option<usize>,
    pub is_struct: bool,
}

impl TypedefQuery {
    fn pointer() -> Self {
        Self {
            size: Some(crate::common::types::target_ptr_size()),
            ..Self::default()
        }
    }

    fn array(self, bound: Option<&Expr>) -> Self {
        let size = match bound {
            None => Some(0),
            Some(bound) => Parser::eval_const_int_expr(bound)
                .and_then(|count| usize::try_from(count).ok())
                .and_then(|count| self.size?.checked_mul(count)),
        };
        Self {
            size,
            ..Self::default()
        }
    }
}

impl Parser {
    /// Borrow the written type, but never visit a record's fields or a
    /// function's parameters. The actual layout and callable type belong to
    /// sema. Only array element and typeof-type scalar queries need descent.
    pub(super) fn typedef_query(&self, spec: &TypeSpecifier) -> Option<TypedefQuery> {
        match spec {
            TypeSpecifier::TypedefName(name) => self.typedef_queries.get(name).copied(),
            TypeSpecifier::Pointer(..) | TypeSpecifier::FunctionPointer(..) => {
                Some(TypedefQuery::pointer())
            }
            TypeSpecifier::Array(element, bound) => {
                Some(self.typedef_query(element)?.array(bound.as_deref()))
            }
            TypeSpecifier::TypeofType(inner, _) => Some(TypedefQuery {
                vector_element_size: self.typedef_query(inner)?.vector_element_size,
                ..TypedefQuery::default()
            }),
            _ => {
                let size = Self::try_sizeof_type_spec(spec);
                let vector_element_size = match spec {
                    // Validate lane eligibility, not the x87 storage stride:
                    // the final layout is resolved by ExtVectorLayout.
                    TypeSpecifier::LongDouble => Some(16),
                    TypeSpecifier::Char
                    | TypeSpecifier::SignedChar
                    | TypeSpecifier::UnsignedChar
                    | TypeSpecifier::PlainUnsignedChar
                    | TypeSpecifier::Short
                    | TypeSpecifier::UnsignedShort
                    | TypeSpecifier::Int
                    | TypeSpecifier::UnsignedInt
                    | TypeSpecifier::Signed
                    | TypeSpecifier::Unsigned
                    | TypeSpecifier::Long
                    | TypeSpecifier::UnsignedLong
                    | TypeSpecifier::LongLong
                    | TypeSpecifier::UnsignedLongLong
                    | TypeSpecifier::Float
                    | TypeSpecifier::Double
                    | TypeSpecifier::Int128
                    | TypeSpecifier::UnsignedInt128
                    | TypeSpecifier::Bool => size,
                    _ => None,
                };
                Some(TypedefQuery {
                    size,
                    vector_element_size,
                    is_struct: matches!(spec, TypeSpecifier::Struct(..)),
                })
            }
        }
    }

    pub(super) fn typedef_query_with_derived(
        &self,
        spec: &TypeSpecifier,
        derived: &[DerivedDeclarator],
    ) -> Option<TypedefQuery> {
        let mut query = self.typedef_query(spec);
        for part in derived {
            query = match part {
                DerivedDeclarator::Pointer(..) | DerivedDeclarator::FunctionPointer(..) => {
                    Some(TypedefQuery::pointer())
                }
                DerivedDeclarator::Array(bound) => query.map(|query| query.array(bound.as_deref())),
                // Function-size extensions remain sema-deferred. A function
                // typedef must not masquerade as its scalar return type.
                DerivedDeclarator::Function(..) => Some(TypedefQuery::default()),
            };
        }
        query
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::lexer::Lexer;

    fn parse(source: &str) -> Parser {
        let mut parser = Parser::new(Lexer::new(source, 0).tokenize());
        parser.parse();
        assert_eq!(parser.error_count, 0);
        parser
    }

    #[test]
    fn cache_has_no_owned_ast_and_record_layout_is_deferred() {
        assert!(!std::mem::needs_drop::<TypedefQuery>());
        let parser = parse("typedef struct { struct Inner { int x; } member; } Record;");
        let query = parser.typedef_queries.get("Record").unwrap();
        assert!(query.is_struct);
        assert_eq!(query.size, None);
        assert_eq!(query.vector_element_size, None);
    }

    #[test]
    fn scalar_aliases_capture_exact_facts_without_a_spelling_chain() {
        let parser = parse("typedef int Scalar; typedef Scalar Alias; typedef Alias Again;");
        for name in ["Scalar", "Alias", "Again"] {
            assert_eq!(
                parser.typedef_queries[name],
                TypedefQuery {
                    size: Some(4),
                    vector_element_size: Some(4),
                    is_struct: false,
                }
            );
        }
    }

    #[test]
    fn pointer_array_and_callable_queries_do_not_read_record_bodies() {
        let parser = parse(concat!(
            "typedef struct { struct { int x; } inner; } Record, *Pointer;",
            "typedef int Array[4], Fn(int), (*Callback)(int);",
        ));
        assert_eq!(parser.typedef_queries["Pointer"], TypedefQuery::pointer());
        assert_eq!(parser.typedef_queries["Callback"], TypedefQuery::pointer());
        assert_eq!(parser.typedef_queries["Array"].size, Some(16));
        assert_eq!(parser.typedef_queries["Fn"], TypedefQuery::default());
        for name in ["Pointer", "Array", "Fn", "Callback"] {
            assert_eq!(parser.typedef_queries[name].vector_element_size, None);
            assert!(!parser.typedef_queries[name].is_struct);
        }
    }

    #[test]
    fn missing_local_alias_stays_deferred_but_pointer_size_is_known() {
        let parser = parse("int object;");
        let unknown = TypeSpecifier::TypedefName("Local".to_owned());
        assert_eq!(parser.typedef_query(&unknown), None);
        assert_eq!(
            parser.typedef_query_with_derived(
                &unknown,
                &[DerivedDeclarator::Pointer(
                    crate::common::types::AddressSpace::Default,
                    0
                ),]
            ),
            Some(TypedefQuery::pointer())
        );
    }

    #[test]
    fn overflowed_array_size_is_deferred_without_panicking() {
        let query = TypedefQuery {
            size: Some(usize::MAX),
            ..TypedefQuery::default()
        };
        let bound = Expr::IntLiteral(2, crate::common::source::Span::dummy());
        assert_eq!(query.array(Some(&bound)).size, None);
    }
}
