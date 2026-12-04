//! Shared literal/attribute format checking. Indexing is declaration-owned,
//! and format_arg wrappers are resolved through their visible callable type.
use super::{FormatExpectation, FormatLength, SemanticAnalyzer, gcc_format_type_name};
use crate::common::declaration_use::{FormatContract, FormatStyle};
use crate::common::error::WarningKind as W;
use crate::common::source::Span;
use crate::common::types::{CType, PtrQuals};
use crate::frontend::parser::ast::Expr;
use std::collections::BTreeSet;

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

/// Operand numbers are relative to the first variadic argument, not the
/// format parameter. Track only positions actually spelled/consumed, so a
/// vprintf format cannot allocate memory proportional to an attacker-supplied
/// operand number. The three-state mode permits argument-free %%/%m/%*scanf.
struct FormatArguments {
    first: usize,
    count: Option<usize>,
    next: usize,
    positional: Option<bool>,
    used: BTreeSet<usize>,
}

impl FormatArguments {
    fn new(first: usize, argument_count: usize) -> Self {
        Self {
            first,
            count: (first != 0).then(|| argument_count.saturating_sub(first - 1)),
            next: 1,
            positional: None,
            used: BTreeSet::new(),
        }
    }

    fn explicit(&mut self, position: Option<usize>) -> Result<(), &'static str> {
        let Some(position) = position else {
            return Ok(());
        };
        if self.positional == Some(false) {
            return Err("'$'operand number used after format without operand number");
        }
        // GCC parses an operand as a positive int even on 64-bit targets.
        // Check before adding the call's prefix or looking up an argument.
        if position == 0
            || position > i32::MAX as usize
            || self.count.is_some_and(|count| position > count)
        {
            return Err("operand number out of range in format");
        }
        self.positional = Some(true);
        self.used.insert(position);
        Ok(())
    }

    fn take(&mut self, position: Option<usize>) -> Result<usize, &'static str> {
        self.explicit(position)?;
        let position = if let Some(position) = position {
            position
        } else {
            if self.positional == Some(true) {
                return Err("missing $ operand number in format");
            }
            self.positional = Some(false);
            let position = self.next;
            self.next = self.next.saturating_add(1);
            self.used.insert(position);
            position
        };
        self.first
            .saturating_sub(1)
            .checked_add(position - 1)
            .ok_or("operand number out of range in format")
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

/// Target-dependent conversion types, independent of grammar and reporting.
fn format_expectation(
    scan: bool,
    conversion: u8,
    length: FormatLength,
) -> Option<FormatExpectation> {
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
    if scan {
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
            b'u' | b'o' | b'x' | b'X' | b'b' => Some(FormatExpectation::PointerTo(integer(false))),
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

        self.check_printf_scanf_format(
            format,
            format_span,
            format_index,
            first_argument,
            scan,
            args,
        );
    }

    fn check_printf_scanf_format(
        &self,
        format: &str,
        format_span: Span,
        format_index: usize,
        first_argument: usize,
        scan: bool,
        args: &[Expr],
    ) {
        let mut cursor = 0usize;
        let mut arguments = FormatArguments::new(first_argument, args.len());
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
            if let Err(message) = arguments.explicit(value_position) {
                self.report_source_warning(W::Format, message, format_span);
                return;
            }
            let mut width_argument = None;
            let mut precision_argument = None;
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
                match arguments.take(width_position) {
                    Ok(index) => width_argument = Some((index, width_position)),
                    Err(message) => {
                        self.report_source_warning(W::Format, message, format_span);
                        return;
                    }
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
                    match arguments.take(precision_position) {
                        Ok(index) => precision_argument = Some((index, precision_position)),
                        Err(message) => {
                            self.report_source_warning(W::Format, message, format_span);
                            return;
                        }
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

            let mut expectation = format_expectation(scan, conversion, length);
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
            let value_argument = if expectation.is_some() && !suppressed {
                match arguments.take(value_position) {
                    Ok(index) => Some(index),
                    Err(message) => {
                        self.report_source_warning(W::Format, message, format_span);
                        return;
                    }
                }
            } else {
                None
            };
            // Validate the whole conversion before diagnosing its arguments:
            // a malformed dollar-number grammar wins over width/type errors.
            if first_argument != 0 {
                for (index, specifier) in [
                    width_argument.map(|(i, p)| (i, FormatSpecifier::Width(p))),
                    precision_argument.map(|(i, p)| (i, FormatSpecifier::Precision(p))),
                ]
                .into_iter()
                .flatten()
                {
                    self.check_format_argument(
                        args,
                        format_index,
                        Some(index),
                        FormatExpectation::Exact(CType::Int),
                        specifier,
                        format_span,
                    );
                }
                if let Some(index) = value_argument
                    && let Some(expectation) = expectation
                {
                    self.check_format_argument(
                        args,
                        format_index,
                        Some(index),
                        expectation,
                        FormatSpecifier::Conversion(&specifier),
                        format_span,
                    );
                }
            }
        }
        self.check_format_argument_usage(&arguments, args, scan, format_span);
    }

    fn check_format_argument_usage(
        &self,
        arguments: &FormatArguments,
        args: &[Expr],
        scan: bool,
        span: Span,
    ) {
        if arguments.positional != Some(true) {
            if arguments
                .count
                .is_some_and(|count| arguments.next - 1 < count)
            {
                self.report_source_warning(
                    W::FormatExtraArgs,
                    "too many arguments for format",
                    span,
                );
            }
            return;
        }
        let maximum = arguments.used.last().copied().unwrap_or(0);
        let mut pointer_gap = false;
        let mut reported = 0;
        // A vprintf %2147483647$d must not allocate/iterate two billion
        // slots. The diagnostic engine renders at most 200 of either severity;
        // emit its cap sentinel as well, then stop generating invisible gaps.
        let budget = crate::common::error::DiagnosticEngine::MAX_RENDERED_WARNINGS
            .max(crate::common::error::DiagnosticEngine::MAX_RENDERED_ERRORS)
            + 1;
        if scan && arguments.count.is_none() {
            pointer_gap = arguments.used.len() < maximum;
        } else {
            for position in 1..maximum {
                if arguments.used.contains(&position) {
                    continue;
                }
                let pointer = scan
                    && args
                        .get(arguments.first.saturating_sub(1) + position - 1)
                        .and_then(|arg| self.expr_type_checker().infer_expr_ctype(arg))
                        .is_some_and(|ty| matches!(ty.decayed_value_ctype(), CType::Pointer(..)));
                if pointer {
                    pointer_gap = true;
                    continue;
                }
                self.report_source_warning(W::Format, format!(
                    "format argument {position} unused before used argument {maximum} in '$'-style format"
                ), span);
                reported += 1;
                if reported == budget {
                    break;
                }
            }
        }
        if pointer_gap || arguments.count.is_some_and(|count| maximum < count) {
            self.report_source_warning(
                W::FormatExtraArgs,
                "unused arguments in '$'-style format",
                span,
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

#[cfg(test)]
mod argument_tests {
    use super::*;

    #[test]
    fn positional_indices_start_at_the_first_variadic_argument() {
        let mut args = FormatArguments::new(4, 5);
        assert_eq!(args.take(Some(1)), Ok(3));
        assert_eq!(args.take(Some(2)), Ok(4));
        assert_eq!(
            args.take(Some(3)),
            Err("operand number out of range in format")
        );
    }

    #[test]
    fn zero_huge_and_overflowing_positions_are_rejected_before_indexing() {
        for position in [0, i32::MAX as usize + 1, usize::MAX] {
            let mut args = FormatArguments::new(0, 2);
            assert_eq!(
                args.take(Some(position)),
                Err("operand number out of range in format")
            );
            assert!(args.used.is_empty());
        }
        let mut args = FormatArguments::new(usize::MAX, 0);
        assert!(args.take(Some(1)).is_err());
    }

    #[test]
    fn va_formats_track_spelled_positions_not_the_numeric_range() {
        let mut args = FormatArguments::new(0, 2);
        assert_eq!(
            args.take(Some(i32::MAX as usize)),
            Ok(i32::MAX as usize - 1)
        );
        assert_eq!(args.used.len(), 1);
    }

    #[test]
    fn format_mode_is_decided_only_by_an_argument_consuming_directive() {
        let mut args = FormatArguments::new(2, 3);
        assert_eq!(args.explicit(None), Ok(()));
        assert_eq!(args.positional, None);
        assert_eq!(args.take(Some(2)), Ok(2));
        assert_eq!(args.take(None), Err("missing $ operand number in format"));
        let mut args = FormatArguments::new(2, 3);
        assert_eq!(args.take(None), Ok(1));
        assert_eq!(
            args.take(Some(2)),
            Err("'$'operand number used after format without operand number")
        );
    }

    #[test]
    fn huge_decimal_width_rewinds_without_a_dollar_and_saturates_with_one() {
        let digits = b"99999999999999999999999999999999999999";
        let mut cursor = 0;
        assert_eq!(parse_position(digits, &mut cursor), None);
        assert_eq!(cursor, 0);
        let mut bytes = digits.to_vec();
        bytes.push(b'$');
        assert_eq!(parse_position(&bytes, &mut cursor), Some(usize::MAX));
        assert_eq!(cursor, bytes.len());
    }
}
