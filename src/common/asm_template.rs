//! The one syntax an `asm` template has behind the parser.
//!
//! GCC has two kinds of `asm` statement, told apart by a colon and by
//! nothing else:
//!
//! * `asm("text")` is *basic*.  The text goes to the assembler as it is
//!   written (`ASM_INPUT`): a `%` is a percent sign, a brace is a brace.
//! * `asm("text" : ...)` is *extended*, even when nothing follows the
//!   colon.  The text is a template (`ASM_OPERANDS`, `output_asm_insn`):
//!   `%0` is an operand, `%%` a percent sign, `%=` a number, and where the
//!   assembler has two dialects (x86) `{att|intel}` chooses one and `%{`,
//!   `%|`, `%}` are the three characters themselves.
//!
//! Measured, GCC 16.2, x86-64, the text between `#APP` and `#NO_APP`:
//!
//! | statement | text |
//! |---|---|
//! | `asm("nop # %k1 %0 %% %= {a\|b} %{")` | `nop # %k1 %0 %% %= {a\|b} %{` |
//! | `asm("nop # %% %= {a\|b} %{ %}" : )` | `nop # % 41 a { }` |
//!
//! Everything behind the parser used to tell the two apart by whether the
//! statement had operands, clobbers or labels, and read a template in both.
//! That is wrong in both directions.  A basic statement that names a mask
//! register was refused -- `asm("kmovw %k1, %eax")` is "operand number out
//! of range", `%k1` read as operand 1 printed as a 32-bit register -- and
//! its `%%` and `%=` were rewritten.  An extended statement with nothing
//! behind its colon kept its `{att|intel}` and its `%{`.
//!
//! The kind is known where the colon is seen, and the text can carry it:
//! the parser rewrites the text of a basic statement into the template
//! that prints it ([`basic_as_extended`]).  From there on every statement
//! is a template and no reader has to ask which kind it is -- the readers
//! that scan for operands (`%b0` wants a byte register, `%ymm15` is taken)
//! were never told, and saw operands in basic text.

use std::borrow::Cow;

use crate::common::types::target_has_assembler_dialects;

/// The extended template that prints `text`, the text of a basic `asm`
/// statement, as it is written: `%` becomes `%%`, and on a target whose
/// assembler has dialects `{`, `|` and `}` become `%{`, `%|` and `%}`.
/// Borrowed when the text has none of them, which is most text that is
/// not x86 AT&T syntax.
pub(crate) fn basic_as_extended(text: &str) -> Cow<'_, str> {
    escape(text, target_has_assembler_dialects())
}

fn escape(text: &str, dialects: bool) -> Cow<'_, str> {
    let special = |byte: u8| byte == b'%' || (dialects && matches!(byte, b'{' | b'|' | b'}'));
    let count = text.bytes().filter(|&byte| special(byte)).count();
    if count == 0 {
        return Cow::Borrowed(text);
    }
    // The four characters are ASCII, so a run between two of them is whole
    // characters and is copied as one.
    let mut template = String::with_capacity(text.len() + count);
    let mut run = 0;
    for (at, byte) in text.bytes().enumerate() {
        if special(byte) {
            template.push_str(&text[run..at]);
            template.push('%');
            run = at;
        }
    }
    template.push_str(&text[run..]);
    Cow::Owned(template)
}

#[cfg(test)]
mod tests {
    use super::escape;
    use std::borrow::Cow;

    #[test]
    fn text_without_the_characters_is_borrowed() {
        for text in ["", "nop", "movl $1, (,1)\n\tret", "ld1 [x0]", "caf\u{e9}"] {
            assert!(matches!(escape(text, true), Cow::Borrowed(_)), "{text:?}");
        }
        // Braces are text where the assembler has one dialect.
        let neon = "ld1 {v0.4s}, [x0] | x";
        assert!(matches!(escape(neon, false), Cow::Borrowed(_)));
    }

    #[test]
    fn every_special_character_is_escaped_once() {
        for (text, dialects, template) in [
            ("kmovw %k1, %eax", true, "kmovw %%k1, %%eax"),
            ("nop # %0 %% %= %", true, "nop # %%0 %%%% %%= %%"),
            (
                "vmovdqa32 %zmm0, %zmm1{%k1}{z}",
                true,
                "vmovdqa32 %%zmm0, %%zmm1%{%%k1%}%{z%}",
            ),
            ("{a|b} } | {", true, "%{a%|b%} %} %| %{"),
            ("%{", true, "%%%{"),
            (".type f, %function", false, ".type f, %%function"),
            (
                "ld1 {v0.4s}, [x0] // 100%",
                false,
                "ld1 {v0.4s}, [x0] // 100%%",
            ),
            (
                "# \u{20ac}%\u{1f980}{\u{e9}}",
                true,
                "# \u{20ac}%%\u{1f980}%{\u{e9}%}",
            ),
        ] {
            assert_eq!(escape(text, dialects), template, "{text:?}");
        }
    }
}
