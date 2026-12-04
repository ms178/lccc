//! Shared literal/attribute format checking. Indexing is declaration-owned,
//! and format_arg wrappers are resolved through their visible callable type.
use super::{FormatExpectation, FormatLength, SemanticAnalyzer, gcc_format_type_name};
use crate::common::declaration_use::{FormatContract, FormatStyle};
use crate::common::error::WarningKind as W;
use crate::common::source::Span;
use crate::common::types::{CType, PtrQuals};
use crate::frontend::parser::ast::Expr;

enum FormatSpecifier<'a> {
    Conversion(&'a str),
    Width(Option<usize>),
    Precision(Option<usize>),
}
impl FormatSpecifier<'_> {
    fn description(&self) -> String {
        match self {
            Self::Conversion(s) => format!("format '{s}'"),
            Self::Width(position) => format!(
                "field width specifier '{}'",
                if position.is_some() { "$" } else { "*" }
            ),
            Self::Precision(Some(position)) => format!("field precision specifier '{position}$'"),
            Self::Precision(None) => "field precision specifier '.*'".to_owned(),
        }
    }
}

impl SemanticAnalyzer {
    fn literal_format<'a>(&self, expr: &'a Expr) -> Option<(&'a str, Span)> {
        let mut expr = expr;
        loop {
            match expr {
                Expr::StringLiteral(s, span) => return Some((s, *span)),
                Expr::FunctionCall(callee, args, _) => {
                    let ty = self.expr_type_checker().infer_expr_ctype(callee)?;
                    let index = ty.get_function_type()?.diagnostics.as_ref()?.format_arg?;
                    expr = args.get(index.checked_sub(1)?)?;
                }
                _ => return None,
            }
        }
    }
    pub(super) fn check_format_call(&self, callee: &Expr, args: &[Expr], span: Span) {
        if !self.warning_on(W::Format, span) {
            return;
        }
        let ty = self.expr_type_checker().infer_expr_ctype(callee);
        let contracts = ty
            .as_ref()
            .and_then(CType::get_function_type)
            .and_then(|ft| ft.diagnostics.as_ref());
        if let Some(attrs) = contracts
            && !attrs.formats.is_empty()
        {
            for contract in &attrs.formats {
                self.check_format_contract(contract, args, span);
            }
            return;
        }
        let Expr::Identifier(name, _) = callee else {
            return;
        };
        if !name.starts_with("__builtin_")
            && (!self.builtin_policy.recognizes_unprefixed_builtin(name)
                || self
                    .symbol_table
                    .lookup(name)
                    .is_some_and(|s| !matches!(s.ty, CType::Function(_))))
        {
            return;
        }
        let name = name.strip_prefix("__builtin_").unwrap_or(name);
        let (style, index, first) = match name {
            "printf" => (FormatStyle::Printf, 1, 2),
            "fprintf" | "dprintf" | "sprintf" | "asprintf" => (FormatStyle::Printf, 2, 3),
            "snprintf" => (FormatStyle::Printf, 3, 4),
            "__printf_chk" => (FormatStyle::Printf, 2, 3),
            "__fprintf_chk" => (FormatStyle::Printf, 3, 4),
            "__sprintf_chk" => (FormatStyle::Printf, 4, 5),
            "__snprintf_chk" => (FormatStyle::Printf, 5, 6),
            "vprintf" => (FormatStyle::Printf, 1, 0),
            "vfprintf" | "vsprintf" | "vdprintf" | "vasprintf" => (FormatStyle::Printf, 2, 0),
            "vsnprintf" => (FormatStyle::Printf, 3, 0),
            "scanf" | "__isoc99_scanf" => (FormatStyle::Scanf, 1, 2),
            "fscanf" | "sscanf" | "__isoc99_fscanf" | "__isoc99_sscanf" => {
                (FormatStyle::Scanf, 2, 3)
            }
            "vscanf" => (FormatStyle::Scanf, 1, 0),
            "vfscanf" | "vsscanf" => (FormatStyle::Scanf, 2, 0),
            "strftime" => (FormatStyle::Strftime, 3, 0),
            _ => return,
        };
        self.check_format_contract(
            &FormatContract {
                style,
                format_index: index,
                first_argument: first,
            },
            args,
            span,
        );
    }
    fn check_format_contract(&self, contract: &FormatContract, args: &[Expr], call_span: Span) {
        let Some(format_index) = contract.format_index.checked_sub(1) else {
            return;
        };
        let first_argument = contract.first_argument;
        let scan = contract.style == FormatStyle::Scanf;
        let Some(format_expr) = args.get(format_index) else {
            return;
        };
        let Some((format, format_span)) = self.literal_format(format_expr) else {
            if first_argument == 0 {
                return;
            }
            let no_args = args.len() < first_argument;
            let security = self.warning_on(W::FormatSecurity, call_span);
            if no_args && (security || self.warning_on(W::FormatNonliteral, call_span)) {
                self.report_source_warning(
                    if security {
                        W::FormatSecurity
                    } else {
                        W::FormatNonliteral
                    },
                    "format not a string literal and no format arguments",
                    call_span,
                );
            } else if self.warning_on(W::FormatNonliteral, call_span) {
                self.report_source_warning(
                    W::FormatNonliteral,
                    "format not a string literal, argument types not checked",
                    call_span,
                );
            }
            return;
        };
        if format.is_empty() {
            let kind = match contract.style {
                FormatStyle::Printf => "gnu_printf",
                FormatStyle::Scanf => "gnu_scanf",
                FormatStyle::Strftime => "strftime",
                FormatStyle::Strfmon => "strfmon",
            };
            self.report_source_warning(
                W::FormatZeroLength,
                format!("zero-length {kind} format string"),
                format_span,
            );
        }
        if contract.style == FormatStyle::Strftime {
            let bytes = format.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' && i + 1 < bytes.len() {
                    i += 1;
                    if bytes[i] == b'y' {
                        self.report_source_warning(
                            W::FormatY2k,
                            "'%y' yields only last 2 digits of year",
                            format_span,
                        );
                    } else if matches!(bytes[i], b'D' | b'x') {
                        self.report_source_warning(
                            W::FormatY2k,
                            format!(
                                "'%{}' yields only last 2 digits of year in some locales",
                                bytes[i] as char
                            ),
                            format_span,
                        );
                    }
                }
                i += 1;
            }
            return;
        }
        // Monetary-format type checking is distinct from printf's grammar.
        if contract.style == FormatStyle::Strfmon {
            return;
        }

        fn positional_arg_index(
            format_index: usize,
            sequential: &mut usize,
            position: Option<usize>,
        ) -> Option<usize> {
            if let Some(position) = position {
                (position > 0).then_some(format_index + position)
            } else {
                let index = *sequential;
                *sequential += 1;
                Some(index)
            }
        }

        fn parse_position(bytes: &[u8], cursor: &mut usize) -> Option<usize> {
            let start = *cursor;
            let mut value = 0usize;
            while let Some(digit @ b'0'..=b'9') = bytes.get(*cursor).copied() {
                value = value
                    .saturating_mul(10)
                    .saturating_add((digit - b'0') as usize);
                *cursor += 1;
            }
            if *cursor > start && bytes.get(*cursor) == Some(&b'$') {
                *cursor += 1;
                Some(value)
            } else {
                *cursor = start;
                None
            }
        }

        let ptr_width = crate::common::types::target_ptr_size();
        let signed_word = if ptr_width == 4 {
            CType::Int
        } else {
            CType::Long
        };
        let unsigned_word = if ptr_width == 4 {
            CType::UInt
        } else {
            CType::ULong
        };
        let signed_max = if ptr_width == 4 {
            CType::LongLong
        } else {
            CType::Long
        };
        let unsigned_max = if ptr_width == 4 {
            CType::ULongLong
        } else {
            CType::ULong
        };

        let mut cursor = 0usize;
        let argument_base = first_argument.saturating_sub(2);
        let mut next_argument = first_argument.saturating_sub(1);
        let mut used = vec![false; args.len()];
        let mut positional = false;
        let bytes = format.as_bytes();
        while cursor < bytes.len() {
            if bytes[cursor] != b'%' {
                cursor += 1;
                continue;
            }
            cursor += 1;
            if cursor >= bytes.len() {
                self.report_source_warning(
                    W::Format,
                    "spurious trailing '%' in format",
                    format_span,
                );
                break;
            }
            if bytes[cursor] == b'%' {
                cursor += 1;
                continue;
            }

            // POSIX positional argument: `%2$d`. A non-positional number is
            // width, so rewind unless it is immediately followed by `$`.
            let value_position = parse_position(bytes, &mut cursor);
            positional |= value_position.is_some();
            let suppressed = scan && bytes.get(cursor) == Some(&b'*');
            if suppressed {
                cursor += 1;
            }

            while cursor < bytes.len() && b"#0- +'I".contains(&bytes[cursor]) {
                cursor += 1;
            }

            // Field width. A star consumes an int argument, optionally in
            // positional form (`%*3$d`).
            if !scan && cursor < bytes.len() && bytes[cursor] == b'*' {
                cursor += 1;
                let width_position = parse_position(bytes, &mut cursor);
                let arg_index =
                    positional_arg_index(argument_base, &mut next_argument, width_position);
                if let Some(i) = arg_index
                    && let Some(slot) = used.get_mut(i)
                {
                    *slot = true;
                }
                if first_argument != 0 {
                    self.check_format_argument(
                        args,
                        format_index,
                        arg_index,
                        FormatExpectation::Exact(CType::Int),
                        FormatSpecifier::Width(width_position),
                        format_span,
                    );
                }
            } else {
                while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                    cursor += 1;
                }
            }

            // Precision: a star also consumes an int argument.
            if !scan && cursor < bytes.len() && bytes[cursor] == b'.' {
                cursor += 1;
                if !scan && cursor < bytes.len() && bytes[cursor] == b'*' {
                    cursor += 1;
                    let precision_position = parse_position(bytes, &mut cursor);
                    let arg_index =
                        positional_arg_index(argument_base, &mut next_argument, precision_position);
                    if let Some(i) = arg_index
                        && let Some(slot) = used.get_mut(i)
                    {
                        *slot = true;
                    }
                    if first_argument != 0 {
                        self.check_format_argument(
                            args,
                            format_index,
                            arg_index,
                            FormatExpectation::Exact(CType::Int),
                            FormatSpecifier::Precision(precision_position),
                            format_span,
                        );
                    }
                } else {
                    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                        cursor += 1;
                    }
                }
            }

            let allocate = scan && bytes.get(cursor) == Some(&b'm');
            if allocate {
                cursor += 1;
            }
            let length_start = cursor;
            let length = match bytes.get(cursor).copied() {
                Some(b'h') if bytes.get(cursor + 1) == Some(&b'h') => {
                    cursor += 2;
                    FormatLength::Hh
                }
                Some(b'h') => {
                    cursor += 1;
                    FormatLength::H
                }
                Some(b'l') if bytes.get(cursor + 1) == Some(&b'l') => {
                    cursor += 2;
                    FormatLength::Ll
                }
                Some(b'l') => {
                    cursor += 1;
                    FormatLength::L
                }
                Some(b'j') => {
                    cursor += 1;
                    FormatLength::J
                }
                Some(b'z') | Some(b'Z') => {
                    cursor += 1;
                    FormatLength::Z
                }
                Some(b't') => {
                    cursor += 1;
                    FormatLength::T
                }
                Some(b'L') => {
                    cursor += 1;
                    FormatLength::BigL
                }
                Some(b'q') => {
                    cursor += 1;
                    FormatLength::Ll
                }
                _ => FormatLength::Default,
            };
            let Some(&conversion) = bytes.get(cursor) else {
                self.report_source_warning(
                    W::Format,
                    "conversion lacks type at end of format",
                    format_span,
                );
                break;
            };
            let conversion_cursor = cursor;
            cursor += 1;
            if scan && conversion == b'[' {
                if bytes.get(cursor) == Some(&b'^') {
                    cursor += 1;
                }
                if bytes.get(cursor) == Some(&b']') {
                    cursor += 1;
                }
                while cursor < bytes.len() && bytes[cursor] != b']' {
                    cursor += 1;
                }
                if cursor == bytes.len() {
                    self.report_source_warning(
                        W::Format,
                        "no closing ']' for '%[' format",
                        format_span,
                    );
                } else {
                    cursor += 1;
                }
            }
            let specifier = if scan && conversion == b'[' {
                let end = if bytes.get(cursor.saturating_sub(1)) == Some(&b']') {
                    cursor - 1
                } else {
                    cursor
                };
                format!("%{}", String::from_utf8_lossy(&bytes[length_start..end]))
            } else {
                format!(
                    "%{}{}",
                    String::from_utf8_lossy(&bytes[length_start..conversion_cursor]),
                    conversion as char
                )
            };

            let integer_expectation = |signed: bool| match length {
                FormatLength::Default | FormatLength::Hh | FormatLength::H => {
                    if matches!(length, FormatLength::Hh | FormatLength::H) {
                        FormatExpectation::PromotedInteger { signed }
                    } else if signed {
                        FormatExpectation::Exact(CType::Int)
                    } else {
                        FormatExpectation::Exact(CType::UInt)
                    }
                }
                FormatLength::L => {
                    FormatExpectation::Exact(if signed { CType::Long } else { CType::ULong })
                }
                FormatLength::Ll => FormatExpectation::Exact(if signed {
                    CType::LongLong
                } else {
                    CType::ULongLong
                }),
                FormatLength::J => FormatExpectation::Exact(if signed {
                    signed_max.clone()
                } else {
                    unsigned_max.clone()
                }),
                FormatLength::Z | FormatLength::T => FormatExpectation::Exact(if signed {
                    signed_word.clone()
                } else {
                    unsigned_word.clone()
                }),
                FormatLength::BigL => {
                    FormatExpectation::Exact(if signed { CType::Int } else { CType::UInt })
                }
            };
            let mut expectation = if scan {
                let integer = |signed: bool| -> CType {
                    match length {
                        FormatLength::Hh => {
                            if signed {
                                CType::SChar
                            } else {
                                CType::UChar
                            }
                        }
                        FormatLength::H => {
                            if signed {
                                CType::Short
                            } else {
                                CType::UShort
                            }
                        }
                        FormatLength::L => {
                            if signed {
                                CType::Long
                            } else {
                                CType::ULong
                            }
                        }
                        FormatLength::Ll | FormatLength::BigL => {
                            if signed {
                                CType::LongLong
                            } else {
                                CType::ULongLong
                            }
                        }
                        FormatLength::J => {
                            if signed {
                                signed_max.clone()
                            } else {
                                unsigned_max.clone()
                            }
                        }
                        FormatLength::Z | FormatLength::T => {
                            if signed {
                                signed_word.clone()
                            } else {
                                unsigned_word.clone()
                            }
                        }
                        _ => {
                            if signed {
                                CType::Int
                            } else {
                                CType::UInt
                            }
                        }
                    }
                };
                match conversion {
                    b'd' | b'i' | b'n' => Some(FormatExpectation::PointerTo(integer(true))),
                    b'u' | b'o' | b'x' | b'X' | b'b' => {
                        Some(FormatExpectation::PointerTo(integer(false)))
                    }
                    b'c' | b's' | b'[' => Some(FormatExpectation::PointerTo(
                        if matches!(length, FormatLength::L) {
                            CType::Int
                        } else {
                            CType::Char
                        },
                    )),
                    b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
                        Some(FormatExpectation::PointerTo(match length {
                            FormatLength::L => CType::Double,
                            FormatLength::BigL => CType::LongDouble,
                            _ => CType::Float,
                        }))
                    }
                    b'p' => Some(FormatExpectation::PointerTo(CType::Pointer(
                        Box::new(CType::Void),
                        PtrQuals::GENERIC,
                    ))),
                    _ => None,
                }
            } else {
                match conversion {
                    b'd' | b'i' => Some(integer_expectation(true)),
                    b'o' | b'u' | b'x' | b'X' | b'b' | b'B' => Some(integer_expectation(false)),
                    b'D' => Some(FormatExpectation::Exact(CType::Long)),
                    b'O' | b'U' => Some(FormatExpectation::Exact(CType::ULong)),
                    b'c' => Some(FormatExpectation::Exact(
                        if matches!(length, FormatLength::L) {
                            CType::UInt
                        } else {
                            CType::Int
                        },
                    )),
                    b's' if matches!(length, FormatLength::L) => {
                        Some(FormatExpectation::PointerTo(CType::Int))
                    }
                    b's' => Some(FormatExpectation::CharacterPointer),
                    b'p' => Some(FormatExpectation::AnyPointer),
                    b'n' => {
                        let pointee = match length {
                            FormatLength::Hh => CType::SChar,
                            FormatLength::H => CType::Short,
                            FormatLength::Default => CType::Int,
                            FormatLength::L => CType::Long,
                            FormatLength::Ll => CType::LongLong,
                            FormatLength::J => signed_max.clone(),
                            FormatLength::Z | FormatLength::T => signed_word.clone(),
                            FormatLength::BigL => CType::Int,
                        };
                        Some(FormatExpectation::PointerTo(pointee))
                    }
                    b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => Some(
                        FormatExpectation::Exact(if matches!(length, FormatLength::BigL) {
                            CType::LongDouble
                        } else {
                            CType::Double
                        }),
                    ),
                    // GNU `%m` consumes no argument. An unknown conversion is
                    // left to the compiler's ordinary format-string diagnostics.
                    b'm' | b'%' => None,
                    _ => None,
                }
            };
            if scan
                && allocate
                && let Some(FormatExpectation::PointerTo(inner)) = expectation
            {
                expectation = Some(FormatExpectation::PointerTo(CType::Pointer(
                    Box::new(inner),
                    PtrQuals::GENERIC,
                )));
            }
            if expectation.is_none() && conversion != b'%' && !(conversion == b'm' && !scan) {
                self.report_source_warning(
                    W::Format,
                    format!(
                        "unknown conversion type character '{}' in format",
                        conversion as char
                    ),
                    format_span,
                );
            }
            if suppressed {
                continue;
            }
            if let Some(expectation) = expectation {
                let arg_index =
                    positional_arg_index(argument_base, &mut next_argument, value_position);
                if let Some(i) = arg_index
                    && let Some(slot) = used.get_mut(i)
                {
                    *slot = true;
                }
                if first_argument != 0 {
                    self.check_format_argument(
                        args,
                        format_index,
                        arg_index,
                        expectation,
                        FormatSpecifier::Conversion(&specifier),
                        format_span,
                    );
                }
            }
        }
        if first_argument > 0 && used.iter().skip(first_argument - 1).any(|used| !*used) {
            self.report_source_warning(
                W::FormatExtraArgs,
                if positional {
                    "unused arguments in '$'-style format"
                } else {
                    "too many arguments for format"
                },
                format_span,
            );
        }
    }

    fn check_format_argument(
        &self,
        args: &[Expr],
        format_index: usize,
        arg_index: Option<usize>,
        expected: FormatExpectation,
        specifier: FormatSpecifier<'_>,
        format_span: Span,
    ) {
        let Some(arg_index) = arg_index else {
            return;
        };
        let Some(arg) = args.get(arg_index) else {
            self.diagnostics.borrow_mut().warning_with_kind(
                format!(
                    "{} expects a matching '{}' argument",
                    specifier.description(),
                    expected.description()
                ),
                format_span,
                crate::common::error::WarningKind::Format,
            );
            return;
        };
        let checker = self.expr_type_checker();
        let Some(actual) = checker
            .infer_expr_ctype(arg)
            .map(|ct| checker.bitfield_promoted_if_bitfield(arg, ct))
        else {
            return;
        };
        let sign_mismatch = self.warning_on(W::FormatSignedness, format_span)
            && match &expected {
                FormatExpectation::Exact(want) => {
                    actual.is_integer()
                        && want.is_integer()
                        && want.is_signed() != actual.integer_promoted().is_signed()
                }
                FormatExpectation::PromotedInteger { signed: true } => {
                    actual.is_integer() && !actual.integer_promoted().is_signed()
                }
                _ => false,
            };
        if !expected.accepts(&actual) || sign_mismatch {
            let format_arg = args.get(format_index).map_or(format_span, Expr::span);
            self.diagnostics.borrow_mut().warning_with_kind(
                format!(
                    "{} expects argument of type '{}', but argument {} has type '{}'",
                    specifier.description(),
                    expected.description(),
                    arg_index + 1,
                    gcc_format_type_name(&actual.decayed_value_ctype())
                ),
                format_arg,
                crate::common::error::WarningKind::Format,
            );
        }
    }
}
