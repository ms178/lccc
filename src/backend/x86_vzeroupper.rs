//! `vzeroupper` placement: a dataflow over the text of each function.
//!
//! # Why
//!
//! A function that leaves bits 255:128 of a `%ymm` register in use and then
//! runs legacy SSE code pays for it on every Intel core since Skylake: each
//! legacy write of an XMM register merges into the stale upper half and
//! inherits a dependency on it.  The code a compiler cannot see is the
//! callee's and the caller's, so the state has to be clean wherever control
//! leaves for code that was not handed a wide register: in front of an
//! ordinary call, of a sibling call and of a return.
//!
//! What puts a processor into that state is measured, not assumed
//! (`tests/bench/cpu_model/avx_upper_state.c`, on the Ice Lake Xeon this was
//! written on; the time of a legacy `mulsd` loop behind each line, relative
//! to the time behind `vzeroupper`):
//!
//! | what ran in front                                   | the loop  |
//! |-----------------------------------------------------|-----------|
//! | 256-bit loads into `%ymm0..3`                       | 6.98 x    |
//! | a 512-bit load into `%zmm0`                         | 8.04 x    |
//! | `vpxor %ymm0, %ymm0, %ymm0` (a clear, at 256 bits)  | 6.48 x    |
//! | a 256-bit load into `%ymm0`, then `vpxor %xmm0`     | 6.57 x    |
//! | `vpxor %xmm0`, then a 256-bit *store* of `%ymm0`    | 1.00 x    |
//! | `vptest %ymm0, %ymm0`                               | 1.00 x    |
//! | a 256-bit load into `%ymm16`, 512 bits into `%zmm16`| 0.94-1.00 x |
//! | `vaddps %xmm0, %xmm0, %xmm0`                        | 0.94 x    |
//!
//! So: a *write* of one of `%ymm0..15`/`%zmm0..15` at 256 or 512 bits enters
//! the state, whatever it writes; a read at any width does not; writing the
//! register again at 128 bits does not leave it -- only `vzeroupper` and
//! `vzeroall` do; and registers 16 to 31 are no part of it.  Each of the
//! four is a rule of this pass.
//!
//! # What this replaces
//!
//! The code generators used to decide with one flag (`dirty_upper_ymm`),
//! armed at every site that emits a 256-bit instruction and read where a
//! call or a return is emitted.  A flag in emission order cannot see a loop:
//!
//! ```text
//! .LBB5:
//!     call   sink@PLT          # emitted first: the flag is still clear
//!     vaddps (%r13), %ymm3, %ymm4
//!     ...
//!     jl     .LBB5             # every round but the first calls dirty
//! ```
//!
//! nor can it tell a path that is clean from one that is not: once set it
//! stayed set, so every call and every return emitted after the first wide
//! instruction got a `vzeroupper`, on paths that were clean and behind calls
//! that had cleaned.  It was armed by reads as well as writes (a zero fill
//! through `vpxor %xmm0` and 256-bit stores armed it), and it was only as
//! good as its hundred arming sites (the argument staging loaded a register
//! through four paths, and none of them armed; the EVEX result path missed
//! every mnemonic without a digit).  SQLite 3 built with
//! `-O2 -march=x86-64-v3` carried 3,461 `vzeroupper`; this pass places 24,
//! and a second reader of the text (`scripts/check_vzeroupper_placement.py`)
//! finds none of its 19,290 calls and returns reached dirty.
//!
//! To undo some of what the flag over-armed, a peephole deleted the
//! `vzeroupper` of every function that only reads its incoming state -- and
//! with them the ones a program wrote itself:
//! `void clean(void) { _mm256_zeroupper(); }` compiled to a bare `ret`.
//!
//! # The state
//!
//! The text is the one place where every write is visible, whoever emitted
//! it.  This pass solves, for each line, the set of states some path reaches
//! it in:
//!
//! * `CLEAN`: no upper half of `%ymm0..15` has been written since the state
//!   was last cleaned;
//! * `INHERITED`: in use, and by the caller's doing alone -- this function
//!   was handed a `%ymm`/`%zmm` argument and has written no upper half;
//! * `OWN`: in use by something this function did.
//!
//! | line                                             | state after       |
//! |--------------------------------------------------|-------------------|
//! | writes `%ymm0..15`/`%zmm0..15` (last operand)    | `OWN`             |
//! | `vzeroupper`, `vzeroall`                         | `CLEAN`           |
//! | ordinary call, wide argument or wide result      | `OWN`             |
//! | ordinary call, neither                           | `CLEAN`           |
//! | anything else, reads of a wide register included | unchanged         |
//!
//! A register cleared at 256 or 512 bits (`vpxor %ymm0, %ymm0, %ymm0`) is
//! first rewritten as the 128-bit instruction that clears all of it
//! ([`narrowed_clear`]): the same register contents, and no write of an
//! upper half.  A zero fill -- the commonest use a compiler has for a `%ymm`
//! register -- then asks for nothing.  GCC 16.2 and Clang 23.1 both take any
//! mention of a wide register for the state, and place a `vzeroupper` behind
//! such a fill.
//!
//! # Where a `vzeroupper` may stand
//!
//! At three kinds of line the ABI itself says that no register holds a value
//! above bit 127 that anything will read (a *site*):
//!
//! * an ordinary call that passes no wide argument: every vector register is
//!   the callee's to destroy, so nothing wide lives across it;
//! * a sibling call that passes no wide argument: the function is over;
//! * a return of a function that returns no wide register.
//!
//! Whether a site is reached in a state that asks for the instruction decides
//! only whether one is *useful* there; it is allowed there in any state.  That
//! is what makes the pass safe to be wrong about the state.
//!
//! A `vzeroupper` at the site itself runs on every path into it, the clean
//! ones included.  It may stand earlier instead, behind the last line that
//! has to do with a wide register, if from there *every* path comes to a site
//! before it comes to a line that names a wide register or that this pass
//! cannot read ([`Function::anticipate`]): nothing in between reads what the
//! instruction zeroes, so it is the same program, and the instruction then
//! runs only on the path that made the state:
//!
//! ```text
//!     testl  %esi, %esi                 testl  %esi, %esi
//!     je     .LBB15                     je     .LBB15
//!     vmovups (%rdi), %ymm3             vmovups (%rdi), %ymm3
//!     vaddps (%rdi), %ymm3, %ymm4       vaddps (%rdi), %ymm3, %ymm4
//!     vmovups %ymm4, (%rdi)             vmovups %ymm4, (%rdi)
//! .LBB15:                               vzeroupper
//!     vzeroupper                    .LBB15:
//!     jmp    sink@PLT                   jmp    sink@PLT
//! ```
//!
//! (GCC 16.2 places it so, by lazy code motion over its `AVX_U128` mode.)  It
//! is placed on the edge that leaves the last such line, and only there, so
//! that between two runs of it a site is passed.  An edge whose site keeps an
//! instruction of its own -- because another path reaches that site dirty
//! with no edge to stand on: through a conditional jump whose other way goes
//! on with a wide register, or through an indirect jump -- is taken back
//! ([`Function::drop_edges_served_twice`]).  With that, on every path that
//! ends, no more instructions of this pass run than would with all of them
//! at the sites; the interpreter in the tests counts both on 144,000 paths
//! of 6,000 random functions.
//!
//! What the state asks for:
//!
//! * in front of a call or a sibling call without a wide argument: clean, if
//!   the state may be `INHERITED` or `OWN`;
//! * in front of a return without a wide result: clean, if the state may be
//!   `OWN`.  A return in state `INHERITED` cleans nothing: the state goes back
//!   to the caller that made it, which is in it already and owes the
//!   transition itself (`void st(v8 *p, v8 a) { *p = a; }` is two
//!   instructions, as from GCC; Clang cleans there);
//! * a call that passes a wide argument leaves the state `OWN` whatever the
//!   callee does: one that only reads its arguments returns as it was entered
//!   (Clang's rule; GCC assumes the callee cleaned, and so lets
//!   `void f(v8 *p) { take(*p); sink(); }` enter `sink` dirty).
//!
//! A conditional sibling call (`je sink@PLT`, which the peephole makes of a
//! jump over a sibling call) is a site only for the path that takes it: the
//! other goes on in this function, with whatever it holds.  Where that path
//! is anticipated the instruction stands in front of the comparison the jump
//! reads; where it is not, the jump is taken apart again
//! (`jne .Lvzu_1; vzeroupper; jmp sink@PLT; .Lvzu_1:`).
//!
//! # What the text does not say, the code generator does
//!
//! * `# LCCC_UPPER <in> <ret>` in the prologue: AVX is legal in this function
//!   and the placement is wanted (`-mno-vzeroupper` withholds it); `in` when
//!   a wide argument arrives in a register, `ret` when a wide value is
//!   returned in one.  A function without the marker is not touched: a
//!   function compiled without AVX whose inline assembly uses `%ymm` behind
//!   a CPUID test must not be handed an instruction it cannot run.
//! * the marker block behind a call says the call is an ordinary one.  On
//!   x86-64 every such call has `# LCCC_CALL_ARGS`; `# LCCC_CALL_UPPER
//!   <args> <ret>` says that it passes a wide argument or returns a wide
//!   value, and on IA-32, which has no other marker, stands behind every
//!   ordinary call.  A `call` without a block (a stack probe, `__fentry__`,
//!   the PC thunk, a helper called by name, the setup call of an inline
//!   retpoline) may keep what this pass would destroy -- a wide parameter
//!   still in its register -- and is no site.
//! * `# LCCC_TAIL_CALL` behind a jump makes it a sibling call with the block
//!   that follows; `# LCCC_TAIL_UPPER <args>` behind a jump is the same
//!   statement by the peephole that turned `call f; <epilogue>; ret` into
//!   `<epilogue>; jmp f`.  A jump to a symbol with neither is a transfer this
//!   pass knows nothing about, and is no site.
//!
//! A marker that cannot be read stands for the reading that places nothing.
//! A `vzeroupper` that is in the text already is the program's
//! (`_mm256_zeroupper`) or a deliberate one of the code generator, and
//! stays.  Lines between `#APP` and `#NO_APP` change the state like any
//! other line, are never anticipated across, are never rewritten and are
//! never given an instruction.
//!
//! # Where it runs
//!
//! On x86-64 behind the peephole, on the text every pass is done with (what
//! a pass deleted dirties nothing, what a pass wrote does), and in front of
//! the promotion of legacy encodings, which takes each `vzeroupper` for the
//! end of the upper halves it is.  On IA-32 in front of the peephole, which
//! reads adjacent lines and is not to learn the markers: there they are
//! taken out again ([`Markers::Strip`]).

use crate::backend::peephole_common::inert_directive;
use crate::backend::x86_common::{
    RETURN_THUNK_JUMP, control_instruction, is_function_label, is_insn_line, label_name,
    split_operands,
};

/// The upper halves of `%ymm0..15` are zero.
const CLEAN: u8 = 1;
/// In use by the caller's doing alone: a wide argument arrived, and this
/// function has written no upper half.
const INHERITED: u8 = 2;
/// In use by something this function did.
const OWN: u8 = 4;
const DIRTY: u8 = INHERITED | OWN;

const UPPER_MARKER: &str = "# LCCC_UPPER";
const CALL_UPPER_MARKER: &str = "# LCCC_CALL_UPPER";
const TAIL_UPPER_MARKER: &str = "# LCCC_TAIL_UPPER";
const CALL_ARGS_MARKER: &str = "# LCCC_CALL_ARGS";
const TAIL_CALL_MARKER: &str = "# LCCC_TAIL_CALL";
/// Every marker is a comment that begins so.
const MARKER_PREFIX: &str = "# LCCC_";
/// ... but these bracket the instruction that *follows* them.
const VOLATILE_PREFIX: &str = "# LCCC_VOLATILE_";
/// The labels this pass defines when it takes a conditional sibling call
/// apart.
const SPLIT_LABEL: &str = ".Lvzu_";

/// The prologue marker of a function in which AVX is legal and the placement
/// is wanted: whether a wide argument arrives in a register, and whether a
/// wide value is returned in one.
pub(crate) fn function_marker(wide_in: bool, wide_ret: bool) -> String {
    format!(
        "    {UPPER_MARKER} {} {}",
        u8::from(wide_in),
        u8::from(wide_ret)
    )
}

/// The line of a call's marker block that says whether the call passes a wide
/// argument in a register and whether it returns a wide value in one.
pub(crate) fn call_marker(wide_args: bool, wide_ret: bool) -> String {
    format!(
        "    {CALL_UPPER_MARKER} {} {}",
        u8::from(wide_args),
        u8::from(wide_ret)
    )
}

/// The line behind a jump that a peephole made of a call and a return: the
/// jump is that call, and passes (or does not pass) a wide argument.
pub(crate) fn tail_marker(wide_args: bool) -> String {
    format!("    {TAIL_UPPER_MARKER} {}", u8::from(wide_args))
}

/// Whether `text`, a line less the blanks around it, is the prologue marker.
/// For the peephole that has to know whether a function is placed in.
pub(crate) fn is_function_marker(text: &str) -> bool {
    marker(text, UPPER_MARKER).is_some()
}

/// Whether the marker block that begins at `lines` (the comment lines behind
/// a call) says that the call passes a wide argument.  For the peephole that
/// turns the call into a jump and has to say the same of the jump.
pub(crate) fn block_passes_wide_argument<'a>(lines: impl Iterator<Item = &'a str>) -> bool {
    let mut args_seen = false;
    for line in lines {
        let text = line.trim_ascii();
        if !is_block_line(text) {
            break;
        }
        if marker(text, CALL_ARGS_MARKER).is_some() {
            if args_seen {
                break;
            }
            args_seen = true;
        } else if let Some(rest) = marker(text, CALL_UPPER_MARKER) {
            return two_flags(rest).is_none_or(|(wide_args, _)| wide_args);
        }
    }
    false
}

/// What stands behind the marker `name` on the line `text`, or `None` when
/// the line is not that marker.  A marker with nothing behind it is still
/// the marker: what it would have said is then not legible, and each reader
/// takes the reading that places nothing.
fn marker<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(name)?;
    (rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace())).then_some(rest)
}

/// A line of a marker block: a marker that speaks of the instruction above
/// it.
fn is_block_line(text: &str) -> bool {
    text.starts_with(MARKER_PREFIX) && !text.starts_with(VOLATILE_PREFIX)
}

/// The two flags of a marker line (`<a> <b>`), or `None` when it is not
/// legible.
fn two_flags(rest: &str) -> Option<(bool, bool)> {
    let mut words = rest.split_ascii_whitespace();
    let first = words.next()?.parse::<u32>().ok()?;
    let second = words.next()?.parse::<u32>().ok()?;
    words.next().is_none().then_some((first != 0, second != 0))
}

/// The one flag of a marker line.
fn one_flag(rest: &str) -> Option<bool> {
    let mut words = rest.split_ascii_whitespace();
    let flag = words.next()?.parse::<u32>().ok()?;
    words.next().is_none().then_some(flag != 0)
}

/// `text` without the comment behind it.  No instruction has a string for an
/// operand, so `#` begins a comment wherever it stands.
fn code_of(text: &str) -> &str {
    text.split('#').next().unwrap_or(text).trim_ascii()
}

/// Whether the operands name a 256- or 512-bit register.
fn names_wide(operands: &str) -> bool {
    operands.contains("%ymm") || operands.contains("%zmm")
}

/// Whether an instruction writes bits above 127 of `%ymm0..15` or
/// `%zmm0..15`.
///
/// AT&T writes the destination last.  A wide register in that position is
/// taken for written even where the instruction only reads it (`vptest`):
/// the state is then called in use when it may not be, which costs one
/// `vzeroupper` and never a value.  An EVEX-masked destination is read the
/// same way.  Registers 16 to 31 are not part of the state.
fn writes_upper(mnemonic: &str, operands: &str) -> bool {
    if !mnemonic.starts_with('v') {
        // Legacy encodings leave the upper halves alone, and nothing else
        // names a vector register.
        return false;
    }
    let Some(last) = split_operands(operands).pop() else {
        return false;
    };
    let register = last.split('{').next().unwrap_or(last).trim_ascii();
    let digits = if let Some(digits) = register.strip_prefix("%ymm") {
        digits
    } else if let Some(digits) = register.strip_prefix("%zmm") {
        digits
    } else {
        return false;
    };
    digits.parse::<u32>().is_ok_and(|n| n < 16)
}

/// The 128-bit exclusive-or that clears what `mnemonic` clears when its two
/// sources are one register: `None` for an instruction that does not.
///
/// The list, and the rule below, are the assembler's
/// (`x86::assembler::encoder::optimize`, "what clears a `%ymm` or `%zmm`
/// register is its `%xmm` form"), which makes the same replacement in the
/// finished text; `the_placement_narrows_a_clear_as_the_assembler_does` holds
/// the two together.
fn clearing(mnemonic: &str) -> Option<&'static str> {
    Some(match mnemonic {
        "vpxor" | "vpxord" | "vpxorq" | "vpandn" | "vpandnd" | "vpandnq" | "vpsubb" | "vpsubw"
        | "vpsubd" | "vpsubq" | "vpcmpgtb" | "vpcmpgtw" | "vpcmpgtd" | "vpcmpgtq" => "vpxor",
        "vxorps" | "vandnps" => "vxorps",
        "vxorpd" | "vandnpd" => "vxorpd",
        _ => return None,
    })
}

/// A register cleared at 256 or 512 bits, as the 128-bit instruction that
/// clears all of it; `None` for any other line.
///
/// A VEX-encoded instruction on `%xmm` registers zeroes the rest of the
/// vector register, so the two are the same instruction to everything but
/// the state this pass is about: the wide one is a write of an upper half
/// and puts the processor into it (measured, 6.48 times for the legacy code
/// behind `vpxor %ymm0, %ymm0, %ymm0`), the narrow one does not.  A zero
/// fill is the commonest use a compiler has for a `%ymm` register, and with
/// this it asks for no `vzeroupper` at all.
///
/// The assembler would write the same line in the end.  It is written here
/// so that what this pass reads is what is assembled, whatever stands
/// between the two.
fn narrowed_clear(line: &str) -> Option<String> {
    let code = code_of(line);
    let (mnemonic, operands) = control_instruction(code);
    let name = clearing(mnemonic)?;
    // A prefix in front of it, or a comment behind: not this pass's line.
    if !code.starts_with(mnemonic) || line.contains('#') {
        return None;
    }
    let operands = split_operands(operands);
    let [first, second, to] = operands.as_slice() else {
        return None;
    };
    let wide = |operand: &str| -> Option<(u8, u32)> {
        let (width, digits) = match operand.strip_prefix("%ymm") {
            Some(digits) => (b'y', digits),
            None => (b'z', operand.strip_prefix("%zmm")?),
        };
        let number = digits.parse::<u32>().ok()?;
        (digits.len() <= 2 && number < 32).then_some((width, number))
    };
    let ((width, read), (to_width, to)) = (wide(first)?, wide(to)?);
    if first != second || width != to_width || to >= 16 {
        return None;
    }
    // The register read costs nothing; one below 8 costs no prefix byte.
    let read = match (read < 8, to < 8) {
        (true, _) => read,
        (false, true) => to,
        (false, false) => 0,
    };
    let indent = &line[..line.len() - line.trim_ascii_start().len()];
    let end = &line[line.trim_ascii_end().len()..];
    Some(format!(
        "{indent}{name} %xmm{read}, %xmm{read}, %xmm{to}{end}"
    ))
}

/// Whether some instruction of `text` writes one of `%ymm0..15` or
/// `%zmm0..15` at 256 or 512 bits, as this pass reads a line; a wide clear
/// counts, which is narrowed only when the function is placed in.  For the
/// tests of what a lowering writes.
#[cfg(test)]
pub(crate) fn writes_wide_register(text: &str) -> bool {
    text.lines().any(|line| {
        let code = code_of(line);
        let (mnemonic, operands) = control_instruction(code);
        is_insn_line(code) && writes_upper(mnemonic, operands)
    })
}

/// `jCC` for the opposite condition, or `None` for a jump that has none
/// (`jrcxz`, `loop`).
fn negated_jump(mnemonic: &str) -> Option<&'static str> {
    Some(match mnemonic.strip_prefix('j')? {
        "o" => "jno",
        "no" => "jo",
        "b" | "c" | "nae" => "jae",
        "ae" | "nb" | "nc" => "jb",
        "e" | "z" => "jne",
        "ne" | "nz" => "je",
        "be" | "na" => "ja",
        "a" | "nbe" => "jbe",
        "s" => "jns",
        "ns" => "js",
        "p" | "pe" => "jnp",
        "np" | "po" => "jp",
        "l" | "nge" => "jge",
        "ge" | "nl" => "jl",
        "le" | "ng" => "jg",
        "g" | "nle" => "jle",
        _ => return None,
    })
}

/// What one line does to the state, and where control goes from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Falls through; the state is unchanged, and no upper half is read.
    Plain,
    /// Names a wide register without writing an upper half of the sixteen.
    Reads,
    /// Writes bits above 127 of one of the sixteen legacy-visible registers.
    Dirties,
    /// `vzeroupper` or `vzeroall`.
    Cleans,
    /// Falls through, and is not read: bytes put into the section, a line of
    /// inline assembly, a state save.
    Opaque,
    /// A `call` without a marker block: a stack probe, `__fentry__`, the PC
    /// thunk, a library routine the code generator calls by name, the setup
    /// call of an inline retpoline.  Taken to come back with the state it
    /// was entered in; nothing is placed behind it, because the last of
    /// these does not come back at all (what follows it is the trap its
    /// speculation runs into).
    UnknownCall,
    /// An ordinary call: clobbers every vector register.
    Call { wide_args: bool, wide_ret: bool },
    /// A sibling call: leaves the function for a callee.
    TailCall { wide_args: bool },
    /// A conditional sibling call: leaves for a callee, or falls through.
    CondTailCall { wide_args: bool },
    /// A return.
    Return,
    /// `jmp` to the label on this line of the body.
    Jump(usize),
    /// A conditional jump to the label on this line of the body.
    Branch(usize),
    /// A conditional jump out of the function: leaves, or falls through.
    BranchOut,
    /// An indirect jump inside the function: any label may follow.
    Scatter,
    /// Leaves the function in a way that carries no obligation here.
    Leaves,
}

impl Step {
    /// Whether control may go on to the next line.
    fn falls_through(self) -> bool {
        !matches!(
            self,
            Step::TailCall { .. } | Step::Return | Step::Jump(_) | Step::Scatter | Step::Leaves
        )
    }
}

/// What the comment lines behind an instruction say of it.
#[derive(Clone, Copy, Default)]
struct Block {
    /// `# LCCC_CALL_ARGS` or `# LCCC_CALL_UPPER`: a call the code generator
    /// emitted under the ABI.
    ordinary: bool,
    /// `# LCCC_TAIL_CALL` or `# LCCC_TAIL_UPPER`: the jump is a sibling call.
    tail: bool,
    wide_args: bool,
    wide_ret: bool,
    /// The first line that is not of the block.
    end: usize,
}

/// Read the marker block behind line `at`.
///
/// A block has one `# LCCC_CALL_ARGS`; a second one begins the block of a
/// call that is no longer there (the peephole deleted it, or made a jump of
/// it further down), which says nothing of the instruction at `at`.
fn block_behind(body: &[&str], at: usize) -> Block {
    let mut block = Block::default();
    let mut args_seen = false;
    let mut upper_seen = false;
    let mut k = at + 1;
    while let Some(line) = body.get(k) {
        let text = line.trim_ascii();
        if !is_block_line(text) {
            break;
        }
        if marker(text, CALL_ARGS_MARKER).is_some() {
            if args_seen {
                break;
            }
            args_seen = true;
            block.ordinary = true;
        } else if let Some(rest) = marker(text, CALL_UPPER_MARKER) {
            if !upper_seen {
                upper_seen = true;
                block.ordinary = true;
                // An illegible marker stands for the reading that places
                // nothing: a wide argument.
                (block.wide_args, block.wide_ret) = two_flags(rest).unwrap_or((true, true));
            }
        } else if text == TAIL_CALL_MARKER {
            block.tail = true;
        } else if let Some(rest) = marker(text, TAIL_UPPER_MARKER) {
            block.tail = true;
            if !upper_seen {
                upper_seen = true;
                block.wide_args = one_flag(rest).unwrap_or(true);
            }
        }
        k += 1;
    }
    block.end = k;
    block
}

/// A line of the body as an edit sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
    /// `vzeroupper` in front of this line.
    Before(usize),
    /// The conditional sibling call on this line, taken apart: the opposite
    /// jump over a `vzeroupper` and the jump, to a label in front of line
    /// `resume`.
    Split { at: usize, resume: usize },
}

/// One function: its lines, what each does, and what the prologue says.
struct Function<'a> {
    body: &'a [&'a str],
    steps: Vec<Step>,
    /// Lines that carry a label, for `Step::Scatter`.
    labels: Vec<usize>,
    /// `(target, source)` of every jump to a label of the body, by target.
    jumps: Vec<(usize, usize)>,
    /// Lines from `#APP` up to `#NO_APP`: nothing is placed behind them.
    in_asm: Vec<bool>,
    /// See [`Function::anticipate`].
    anticipated: Vec<bool>,
    wide_in: bool,
    wide_ret: bool,
}

impl<'a> Function<'a> {
    /// The function whose lines are `body` and whose prologue marker says
    /// `wide_in` and `wide_ret`.
    fn read(body: &'a [&'a str], (wide_in, wide_ret): (bool, bool)) -> Self {
        let mut label_lines = crate::common::fx_hash::FxHashMap::default();
        let mut labels = Vec::new();
        for (i, line) in body.iter().enumerate() {
            if let Some(name) = label_name(line) {
                label_lines.entry(name).or_insert(i);
                labels.push(i);
            }
        }
        let mut steps = Vec::with_capacity(body.len());
        let mut in_asm = Vec::with_capacity(body.len());
        let mut jumps = Vec::new();
        let mut asm = false;
        for (i, line) in body.iter().enumerate() {
            let text = line.trim_ascii();
            let step = if text == "#APP" {
                asm = true;
                Step::Plain
            } else if text == "#NO_APP" {
                asm = false;
                // The region is over; what it did is not known.
                Step::Opaque
            } else if text.is_empty() || text.starts_with('#') || label_name(line).is_some() {
                Step::Plain
            } else if !is_insn_line(text) {
                if !asm && inert_directive(text) {
                    Step::Plain
                } else {
                    Step::Opaque
                }
            } else if asm {
                Self::asm_step(code_of(text))
            } else {
                Self::step(body, i, code_of(text), &label_lines)
            };
            if let Step::Jump(target) | Step::Branch(target) = step {
                jumps.push((target, i));
            }
            steps.push(step);
            in_asm.push(asm);
        }
        jumps.sort_unstable();
        let mut function = Self {
            body,
            steps,
            labels,
            jumps,
            in_asm,
            anticipated: Vec::new(),
            wide_in,
            wide_ret,
        };
        function.anticipated = function.anticipate();
        function
    }

    /// A line of inline assembly: it changes the state like any other, and
    /// where it sends control is the program's business -- a jump may reach
    /// any label, a return carries no obligation of this pass.
    fn asm_step(code: &str) -> Step {
        let (mnemonic, operands) = control_instruction(code);
        if matches!(mnemonic, "vzeroupper" | "vzeroall") {
            Step::Cleans
        } else if leaves_for_good(mnemonic) || mnemonic.starts_with("ret") {
            Step::Leaves
        } else if mnemonic.starts_with('j') || mnemonic.starts_with("loop") {
            Step::Scatter
        } else if mnemonic.starts_with("xrstor") || writes_upper(mnemonic, operands) {
            Step::Dirties
        } else {
            Step::Opaque
        }
    }

    fn step(
        body: &[&str],
        at: usize,
        code: &str,
        label_lines: &crate::common::fx_hash::FxHashMap<&str, usize>,
    ) -> Step {
        let (mnemonic, operands) = control_instruction(code);
        match mnemonic {
            "vzeroupper" | "vzeroall" => Step::Cleans,
            "ret" | "retq" | "retl" => Step::Return,
            _ if leaves_for_good(mnemonic) => Step::Leaves,
            "call" | "callq" | "calll" => {
                let block = block_behind(body, at);
                if block.ordinary {
                    Step::Call {
                        wide_args: block.wide_args,
                        wide_ret: block.wide_ret,
                    }
                } else {
                    Step::UnknownCall
                }
            }
            _ if mnemonic.starts_with("lcall") => Step::UnknownCall,
            "jmp" | "jmpq" | "jmpl" => {
                // `-mfunction-return=thunk-extern`: this jump is the return.
                if code == RETURN_THUNK_JUMP {
                    return Step::Return;
                }
                let block = block_behind(body, at);
                if block.tail {
                    Step::TailCall {
                        wide_args: block.wide_args,
                    }
                } else if let Some(&target) = label_lines.get(operands) {
                    Step::Jump(target)
                } else if operands.starts_with('*') {
                    Step::Scatter
                } else {
                    Step::Leaves
                }
            }
            _ if mnemonic.len() > 1 && mnemonic.starts_with('j')
                || mnemonic.starts_with("loop") =>
            {
                let block = block_behind(body, at);
                if block.tail {
                    Step::CondTailCall {
                        wide_args: block.wide_args,
                    }
                } else if let Some(&target) = label_lines.get(operands) {
                    Step::Branch(target)
                } else {
                    Step::BranchOut
                }
            }
            // Restores a state image this pass cannot read.
            _ if mnemonic.starts_with("xrstor") => Step::Dirties,
            // Saves all of it.
            _ if mnemonic.starts_with("xsave") => Step::Opaque,
            _ if writes_upper(mnemonic, operands) => Step::Dirties,
            _ if names_wide(operands) => Step::Reads,
            _ => Step::Plain,
        }
    }

    /// The state behind line `i`, entered in the states `before`.
    fn after(&self, i: usize, before: u8) -> u8 {
        match self.steps[i] {
            Step::Dirties => OWN,
            Step::Cleans => CLEAN,
            Step::Call {
                wide_args,
                wide_ret,
            } => {
                if wide_args || wide_ret {
                    OWN
                } else {
                    CLEAN
                }
            }
            // The `vzeroupper` such a jump is given stands in front of it,
            // so the way that goes on is cleaned with the way that leaves.
            // (One that is taken apart cleans only the way that leaves.)
            Step::CondTailCall { wide_args: false } if self.anticipated[i] => CLEAN,
            _ => before,
        }
    }

    /// Whether line `i` is a site for a path that goes through it: a
    /// `vzeroupper` in front of it destroys nothing.  (A conditional sibling
    /// call is one only for the path that takes it.)
    fn is_site(&self, i: usize) -> bool {
        match self.steps[i] {
            Step::Call { wide_args, .. } | Step::TailCall { wide_args } => !wide_args,
            Step::Return => !self.wide_ret,
            _ => false,
        }
    }

    /// For each line: whether every path from it comes to a site before it
    /// comes to a line that names a wide register, that is not read, or that
    /// leaves the function without being a site.
    ///
    /// The greatest solution: a loop of plain lines is anticipated when its
    /// exits are, which is what puts the instruction in front of a scalar
    /// loop and not behind it.
    fn anticipate(&self) -> Vec<bool> {
        let n = self.steps.len();
        let mut anticipated = vec![true; n];
        let mut work = Vec::new();
        for (i, &step) in self.steps.iter().enumerate() {
            let holds = match step {
                Step::Call { .. } | Step::TailCall { .. } | Step::Return => self.is_site(i),
                // Decided by what follows; nothing follows the last line.
                Step::Plain | Step::Branch(_) => i + 1 < n,
                Step::CondTailCall { wide_args } => !wide_args && i + 1 < n,
                Step::Jump(_) => true,
                Step::Reads
                | Step::Dirties
                | Step::Cleans
                | Step::Opaque
                | Step::UnknownCall
                | Step::BranchOut
                | Step::Scatter
                | Step::Leaves => false,
            };
            if !holds {
                anticipated[i] = false;
                work.push(i);
            }
        }
        while let Some(line) = work.pop() {
            // Whoever falls into `line` and is decided by what follows ...
            if let Some(above) = line.checked_sub(1) {
                if anticipated[above]
                    && matches!(
                        self.steps[above],
                        Step::Plain | Step::Branch(_) | Step::CondTailCall { .. }
                    )
                {
                    anticipated[above] = false;
                    work.push(above);
                }
            }
            // ... and whoever jumps to it.
            let first = self.jumps.partition_point(|&(target, _)| target < line);
            for &(target, source) in &self.jumps[first..] {
                if target != line {
                    break;
                }
                if anticipated[source] {
                    anticipated[source] = false;
                    work.push(source);
                }
            }
        }
        anticipated
    }

    /// The set of states each line is reached in.  `cleaned[i]`: a
    /// `vzeroupper` stands on the edge that falls out of line `i`.
    fn states(&self, cleaned: &[bool]) -> Vec<u8> {
        let n = self.steps.len();
        let mut reached = vec![0u8; n];
        let Some(first) = reached.first_mut() else {
            return reached;
        };
        *first = if self.wide_in { INHERITED } else { CLEAN };
        let mut work = vec![0usize];
        while let Some(i) = work.pop() {
            let after = self.after(i, reached[i]);
            let below = if cleaned[i] { CLEAN } else { after };
            let mut flow = |to: usize, state: u8| {
                if to < n && reached[to] | state != reached[to] {
                    reached[to] |= state;
                    work.push(to);
                }
            };
            match self.steps[i] {
                Step::Jump(target) => flow(target, after),
                Step::Branch(target) => {
                    flow(i + 1, below);
                    flow(target, after);
                }
                Step::Scatter => {
                    for &label in &self.labels {
                        flow(label, after);
                    }
                }
                step if step.falls_through() => flow(i + 1, below),
                _ => {}
            }
        }
        reached
    }

    /// The edges a `vzeroupper` is placed on ahead of the site: the edge that
    /// falls out of line `i` when the state behind `i` may be this
    /// function's own, everything below is anticipated, and `i` is where
    /// that begins -- the line that made the state, or the last one that
    /// stood in the way.
    fn early_edges(&self, reached: &[u8]) -> Vec<bool> {
        let n = self.steps.len();
        let mut early = vec![false; n];
        for i in 0..n.saturating_sub(1) {
            if self.in_asm[i] || !self.anticipated[i + 1] || reached[i] == 0 {
                continue;
            }
            let begins = match self.steps[i] {
                Step::Dirties | Step::Call { .. } => true,
                Step::Reads
                | Step::Opaque
                | Step::Branch(_)
                | Step::BranchOut
                | Step::CondTailCall { .. } => !self.anticipated[i],
                _ => false,
            };
            early[i] = begins && self.after(i, reached[i]) & OWN != 0;
        }
        early
    }

    /// The line in front of which the `vzeroupper` for the conditional
    /// sibling call on line `at` goes: the instruction above it, when that is
    /// a plain one in the same run of lines -- the comparison the jump
    /// reads, which fuses with the jump only while nothing stands between
    /// them.
    fn above_flag_setter(&self, at: usize) -> usize {
        let mut k = at;
        while let Some(above) = k.checked_sub(1) {
            let text = self.body[above].trim_ascii();
            if self.in_asm[above] || label_name(self.body[above]).is_some() {
                break;
            }
            if is_insn_line(text) {
                return if self.steps[above] == Step::Plain {
                    above
                } else {
                    at
                };
            }
            if self.steps[above] != Step::Plain {
                break;
            }
            k = above;
        }
        at
    }

    /// Whether line `i`, reached in the states `state`, is given a
    /// `vzeroupper` of its own: a site that may be entered in a state it must
    /// not hand on.
    fn asks(&self, i: usize, state: u8) -> bool {
        match self.steps[i] {
            Step::Call {
                wide_args: false, ..
            }
            | Step::TailCall { wide_args: false }
            | Step::CondTailCall { wide_args: false } => state & DIRTY != 0,
            Step::Return => !self.wide_ret && state & OWN != 0,
            _ => false,
        }
    }

    /// Take back the edges whose `vzeroupper` would run in front of a site
    /// that keeps one of its own.  Returns whether there was one.
    ///
    /// A site behind an edge may be reached on another way too, and in a
    /// state nothing ahead of it could clean: through a conditional jump
    /// whose other way goes on with a wide register, or through an indirect
    /// jump.  Then the site keeps its instruction, and the path over the
    /// edge would run two.  Without the edge that path runs the one at the
    /// site, like every other.
    fn drop_edges_served_twice(&self, early: &mut [bool], reached: &[u8]) -> bool {
        let n = self.steps.len();
        // The lines from which such a site is reached through lines that do
        // nothing to the state.
        let mut leads = vec![false; n];
        let mut work: Vec<usize> = (0..n).filter(|&i| self.asks(i, reached[i])).collect();
        for &site in &work {
            leads[site] = true;
        }
        while let Some(line) = work.pop() {
            if let Some(above) = line.checked_sub(1) {
                if !leads[above]
                    && matches!(
                        self.steps[above],
                        Step::Plain | Step::Branch(_) | Step::CondTailCall { .. }
                    )
                {
                    leads[above] = true;
                    work.push(above);
                }
            }
            let first = self.jumps.partition_point(|&(target, _)| target < line);
            for &(target, source) in &self.jumps[first..] {
                if target != line {
                    break;
                }
                if !leads[source] {
                    leads[source] = true;
                    work.push(source);
                }
            }
        }
        let mut dropped = false;
        for i in 0..n.saturating_sub(1) {
            if early[i] && leads[i + 1] {
                early[i] = false;
                dropped = true;
            }
        }
        dropped
    }

    /// Where `vzeroupper` goes, in the order of the lines.  Without `ahead`
    /// only at the sites themselves: what the placement ahead of them is
    /// measured against.
    fn edits(&self, ahead: bool) -> Vec<Edit> {
        let nowhere = vec![false; self.steps.len()];
        let mut early = if ahead {
            self.early_edges(&self.states(&nowhere))
        } else {
            nowhere
        };
        // The states with the edges in place.  An edge that is taken back
        // leaves more sites to ask, which may take back more: the edges only
        // ever get fewer, and with none left this is the placement at the
        // sites.
        let reached = loop {
            let reached = self.states(&early);
            if !self.drop_edges_served_twice(&mut early, &reached) {
                break reached;
            }
        };
        let mut edits = Vec::new();
        for (i, &step) in self.steps.iter().enumerate() {
            if self.asks(i, reached[i]) {
                edits.push(match step {
                    Step::CondTailCall { .. } if self.anticipated[i] => {
                        Edit::Before(self.above_flag_setter(i))
                    }
                    Step::CondTailCall { .. } => Edit::Split {
                        at: i,
                        resume: block_behind(self.body, i).end,
                    },
                    _ => Edit::Before(i),
                });
            }
            if early[i] {
                // Behind the line and the block that speaks of it.
                let below = match step {
                    Step::Call { .. } | Step::CondTailCall { .. } => block_behind(self.body, i).end,
                    _ => i + 1,
                };
                edits.push(Edit::Before(below));
            }
        }
        edits
    }
}

/// Mnemonics that leave the function and are no return of it.
fn leaves_for_good(mnemonic: &str) -> bool {
    matches!(mnemonic, "ud2" | "hlt")
        || mnemonic.starts_with("iret")
        || mnemonic.starts_with("sysret")
        || mnemonic.starts_with("sysexit")
        || mnemonic.starts_with("ljmp")
        || mnemonic.starts_with("lret")
}

/// The first number not yet used by a label of this pass in `asm`.
fn first_free_label(asm: &str) -> usize {
    let mut next = 0;
    for (at, _) in asm.match_indices(SPLIT_LABEL) {
        let digits = &asm[at + SPLIT_LABEL.len()..];
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        if let Ok(number) = digits[..end].parse::<usize>() {
            next = next.max(number + 1);
        }
    }
    next
}

/// Whether the markers of this pass stay in the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Markers {
    /// They are comments, and stay: the text goes to the assembler.
    Keep,
    /// The text goes on to a peephole that reads adjacent lines and does
    /// not know them (IA-32).
    Strip,
}

/// Place `vzeroupper` in every function marked `# LCCC_UPPER`.  Returns the
/// number placed.
pub(crate) fn place_vzeroupper(asm: &mut String, markers: Markers) -> usize {
    place(asm, markers, true)
}

fn place(asm: &mut String, markers: Markers, ahead: bool) -> usize {
    // Almost every translation unit has no function with the marker: one
    // substring search, and nothing is copied.
    if !asm.contains(UPPER_MARKER) {
        return 0;
    }
    let lines: Vec<&str> = asm.split_inclusive('\n').collect();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if is_function_label(line) {
            if i > start {
                ranges.push((start, i));
            }
            start = i;
        }
    }
    if lines.len() > start {
        ranges.push((start, lines.len()));
    }

    let mut out = String::with_capacity(asm.len() + 256);
    let mut placed = 0usize;
    let mut narrowed_any = false;
    let mut next_label: Option<usize> = None;
    for (start, end) in ranges {
        let body = &lines[start..end];
        // No marker, or one that cannot be read: the function is not
        // touched.
        let flags = body
            .iter()
            .find_map(|line| marker(line.trim_ascii(), UPPER_MARKER).map(two_flags))
            .flatten();
        // The clears, narrowed; the lines as they are from here on.
        let narrowed: Vec<Option<String>> = match flags {
            Some(_) => narrowed_clears(body),
            None => Vec::new(),
        };
        let storage: Vec<&str>;
        let body: &[&str] = if narrowed.iter().any(Option::is_some) {
            narrowed_any = true;
            storage = body
                .iter()
                .zip(&narrowed)
                .map(|(line, narrow)| narrow.as_deref().unwrap_or(line))
                .collect();
            &storage
        } else {
            body
        };
        // Nearly every function, also of a program built for AVX, never has
        // an upper half in use: it was handed none, writes none and calls
        // nothing that hands one back.  Then every state is `CLEAN`, and
        // there is nothing to solve.
        let edits = match flags {
            Some((wide_in, wide_ret)) if wide_in || may_dirty(body) => {
                Function::read(body, (wide_in, wide_ret)).edits(ahead)
            }
            _ => Vec::new(),
        };
        // By line: the label of a split first (it ends the code above),
        // then the instruction, then the line.
        let mut before = vec![false; body.len() + 1];
        let mut label_at = vec![None; body.len() + 1];
        let mut split = vec![None; body.len()];
        for edit in edits {
            match edit {
                Edit::Before(line) => before[line] = true,
                Edit::Split { at, resume } => {
                    let code = code_of(body[at]);
                    let (mnemonic, target) = control_instruction(code);
                    // A prefix on the jump, or a condition with no opposite:
                    // left as it is.
                    let (Some(negated), true) =
                        (negated_jump(mnemonic), code.starts_with(mnemonic))
                    else {
                        continue;
                    };
                    let number = *next_label.get_or_insert_with(|| first_free_label(asm));
                    next_label = Some(number + 1);
                    split[at] = Some((negated, target, number));
                    label_at[resume] = Some(number);
                }
            }
        }
        for (i, line) in body.iter().enumerate() {
            if let Some(number) = label_at[i] {
                out.push_str(&format!("{SPLIT_LABEL}{number}:\n"));
            }
            if before[i] {
                out.push_str("    vzeroupper\n");
                placed += 1;
            }
            if let Some((negated, target, number)) = split[i] {
                out.push_str(&format!(
                    "    {negated} {SPLIT_LABEL}{number}\n    vzeroupper\n    jmp {target}\n"
                ));
                placed += 1;
                continue;
            }
            if markers == Markers::Strip {
                let text = line.trim_ascii();
                if marker(text, UPPER_MARKER).is_some() || marker(text, CALL_UPPER_MARKER).is_some()
                {
                    continue;
                }
            }
            out.push_str(line);
        }
        // A function whose last line is a call or a jump with nothing behind.
        if let Some(number) = label_at[body.len()] {
            out.push_str(&format!("{SPLIT_LABEL}{number}:\n"));
        }
        if before[body.len()] {
            out.push_str("    vzeroupper\n");
            placed += 1;
        }
    }
    if placed > 0 || narrowed_any || markers == Markers::Strip {
        *asm = out;
    }
    placed
}

/// Whether some line of `body` may put the upper halves in use: it names a
/// wide register, restores a state image, or is a call that hands back a
/// wide value.  A cheap over-approximation of "some step is `Dirties` or a
/// call that leaves the state in use".
fn may_dirty(body: &[&str]) -> bool {
    body.iter().any(|line| {
        line.contains("%ymm")
            || line.contains("%zmm")
            || line.contains("xrstor")
            || line.contains(CALL_UPPER_MARKER)
    })
}

/// For each line of `body`, its narrowed form if it is a wide clear the
/// compiler wrote ([`narrowed_clear`]).  What a person wrote between `#APP`
/// and `#NO_APP` is not rewritten.
fn narrowed_clears(body: &[&str]) -> Vec<Option<String>> {
    let mut in_asm = false;
    body.iter()
        .map(|line| {
            match line.trim_ascii() {
                "#APP" => in_asm = true,
                "#NO_APP" => in_asm = false,
                _ => {}
            }
            // The mnemonics all begin with `v`, and the line must name a
            // wide register: nearly every line fails the first test.
            if in_asm || !(line.contains("%ymm") || line.contains("%zmm")) {
                return None;
            }
            narrowed_clear(line)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pass over `body` inside a function `f` whose prologue says
    /// `# LCCC_UPPER <marker>`; what comes out, less comments, one line each.
    fn placed(marker: &str, body: &str) -> Vec<String> {
        let mut asm = format!("f:\n    # LCCC_UPPER {marker}\n{body}");
        place_vzeroupper(&mut asm, Markers::Keep);
        code_lines(&asm)
    }

    fn code_lines(asm: &str) -> Vec<String> {
        asm.lines()
            .map(str::trim_ascii)
            .filter(|line| !line.is_empty() && !line.starts_with('#') && *line != "f:")
            .map(str::to_string)
            .collect()
    }

    const CALL: &str = "    call g@PLT\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_FP 0\n";
    const WIDE_CALL: &str =
        "    call g@PLT\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_FP 1\n    # LCCC_CALL_UPPER 1 0\n";
    const CALL_WIDE_RESULT: &str =
        "    call g@PLT\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER 0 1\n";
    const TAIL: &str = "    jmp g@PLT\n    # LCCC_TAIL_CALL\n    # LCCC_CALL_ARGS 0\n";
    const WRITE: &str = "    vaddps %ymm1, %ymm2, %ymm3\n";
    const READ: &str = "    vmovups %ymm0, (%rdi)\n";

    #[test]
    fn a_call_inside_a_loop_is_entered_clean_on_every_round() {
        // The call stands above the write of the same round: the flag in
        // emission order saw it clean.  One instruction behind the write
        // serves the back edge and the exit.
        let body = format!(".L1:\n{CALL}{WRITE}    jl .L1\n    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                ".L1:",
                "call g@PLT",
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "jl .L1",
                "ret"
            ]
        );
    }

    #[test]
    fn a_wide_loop_is_cleaned_once_behind_it() {
        // The back edge leads to the write again: nothing inside the loop.
        let body = format!(".L1:\n{WRITE}    jl .L1\n    movl $1, %eax\n    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                ".L1:",
                "vaddps %ymm1, %ymm2, %ymm3",
                "jl .L1",
                "vzeroupper",
                "movl $1, %eax",
                "ret"
            ]
        );
    }

    #[test]
    fn a_scalar_loop_behind_wide_code_runs_clean() {
        let body = format!("{WRITE}.L1:\n    addq $1, %rax\n    jl .L1\n    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                ".L1:",
                "addq $1, %rax",
                "jl .L1",
                "ret"
            ]
        );
    }

    #[test]
    fn a_call_that_few_rounds_make_pays_only_on_those() {
        let body = format!(".L1:\n{WRITE}    je .L2\n{CALL}.L2:\n    jl .L1\n    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                ".L1:",
                "vaddps %ymm1, %ymm2, %ymm3",
                "je .L2",
                "vzeroupper",
                "call g@PLT",
                ".L2:",
                "jl .L1",
                "vzeroupper",
                "ret"
            ]
        );
    }

    #[test]
    fn a_clean_path_gets_nothing() {
        let body = format!("{CALL}{CALL}    ret\n");
        assert_eq!(placed("0 0", &body), ["call g@PLT", "call g@PLT", "ret"]);
        // The second call is entered clean: one `vzeroupper`, not two.
        let body = format!("{WRITE}{CALL}{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "call g@PLT",
                "call g@PLT",
                "ret"
            ]
        );
    }

    #[test]
    fn the_arm_that_made_the_state_cleans_it() {
        // GCC 16.2's placement: in front of the join, not behind it.
        let body = format!("    je .L1\n{WRITE}.L1:\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "je .L1",
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                ".L1:",
                "call g@PLT",
                "ret"
            ]
        );
        // The arm that arrives by a jump of its own.
        let body = format!("    jne .L2\n.L1:\n{CALL}    ret\n.L2:\n{WRITE}    jmp .L1\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "jne .L2",
                ".L1:",
                "call g@PLT",
                "ret",
                ".L2:",
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "jmp .L1"
            ]
        );
        // The arm that arrives by a conditional jump whose other way goes on
        // with a wide register: no edge to stand on, so at the site.
        let body = format!("{WRITE}    jne .L1\n{READ}    ret\n.L1:\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "jne .L1",
                "vmovups %ymm0, (%rdi)",
                "vzeroupper",
                "ret",
                ".L1:",
                "vzeroupper",
                "call g@PLT",
                "ret"
            ]
        );
    }

    #[test]
    fn a_function_without_the_marker_is_not_touched() {
        // Compiled without AVX; its inline assembly is guarded by CPUID.
        let text = format!("f:\n#APP\n{WRITE}#NO_APP\n{CALL}    ret\n");
        let mut asm = text.clone();
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 0);
        assert_eq!(asm, text);
        // An illegible marker is none.
        for marker in ["", "1", "1 0 0", "x 0", "0 -"] {
            let text = format!("f:\n    # LCCC_UPPER {marker}\n{WRITE}{CALL}    ret\n");
            let mut asm = text.clone();
            assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 0, "{marker:?}");
            assert_eq!(asm, text);
        }
    }

    #[test]
    fn the_state_a_caller_made_goes_back_to_it() {
        // `void st(v8 *p, v8 a) { *p = a; }`: only reads what it was given.
        assert_eq!(
            placed("1 0", &format!("{READ}    ret\n")),
            ["vmovups %ymm0, (%rdi)", "ret"]
        );
        // ... but a callee that was handed nothing must not inherit it,
        assert_eq!(
            placed("1 0", &format!("{READ}{CALL}    ret\n")),
            ["vmovups %ymm0, (%rdi)", "vzeroupper", "call g@PLT", "ret"]
        );
        // ... nor a sibling callee,
        assert_eq!(
            placed("1 0", &format!("{READ}{TAIL}")),
            ["vmovups %ymm0, (%rdi)", "vzeroupper", "jmp g@PLT"]
        );
        // ... and once this function writes an upper half the state is its own.
        assert_eq!(
            placed("1 0", "    vmovaps %ymm0, %ymm2\n    ret\n"),
            ["vmovaps %ymm0, %ymm2", "vzeroupper", "ret"]
        );
        // A parameter nobody reads: `void f(v8 a) { g(); g(); }`.
        assert_eq!(
            placed("1 0", &format!("{CALL}{CALL}    ret\n")),
            ["vzeroupper", "call g@PLT", "call g@PLT", "ret"]
        );
    }

    #[test]
    fn a_wide_value_on_its_way_out_is_never_cleaned() {
        // A wide argument: nothing in front of the call, and the state is
        // this function's afterwards, whatever the callee does.
        assert_eq!(
            placed(
                "0 0",
                &format!("    vmovups (%rsi), %ymm0\n{WIDE_CALL}    ret\n")
            ),
            ["vmovups (%rsi), %ymm0", "call g@PLT", "vzeroupper", "ret"]
        );
        // The same through a sibling call.
        let wide_tail = "    jmp g@PLT\n    # LCCC_TAIL_CALL\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER 1 0\n";
        assert_eq!(
            placed("1 0", &format!("    vmovaps %ymm1, %ymm0\n{wide_tail}")),
            ["vmovaps %ymm1, %ymm0", "jmp g@PLT"]
        );
        // A wide return value.
        assert_eq!(
            placed("0 1", &format!("{WRITE}    ret\n")),
            ["vaddps %ymm1, %ymm2, %ymm3", "ret"]
        );
        assert_eq!(
            placed("0 1", &format!("{WRITE}    jmp __x86_return_thunk\n")),
            ["vaddps %ymm1, %ymm2, %ymm3", "jmp __x86_return_thunk"]
        );
        // A marker that cannot be read stands for the wide reading.
        let odd = "    call g@PLT\n    # LCCC_CALL_UPPER ?\n";
        assert_eq!(
            placed("0 0", &format!("{WRITE}{odd}    ret\n")),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "call g@PLT",
                "vzeroupper",
                "ret"
            ]
        );
        let odd = "    jmp g@PLT\n    # LCCC_TAIL_UPPER\n";
        assert_eq!(
            placed("0 0", &format!("{WRITE}{odd}")),
            ["vaddps %ymm1, %ymm2, %ymm3", "jmp g@PLT"]
        );
    }

    #[test]
    fn a_call_that_returns_a_wide_value_leaves_the_state_in_use() {
        // Entered clean, nothing in front; `%ymm0` is only read behind it.
        let body = format!("{CALL_WIDE_RESULT}{READ}{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "call g@PLT",
                "vmovups %ymm0, (%rdi)",
                "vzeroupper",
                "call g@PLT",
                "ret"
            ]
        );
        // Entered in use and passing nothing wide: the callee starts clean;
        // its result is not read, so the state is cleaned right behind it.
        let body = format!("{WRITE}{CALL_WIDE_RESULT}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "call g@PLT",
                "vzeroupper",
                "ret"
            ]
        );
    }

    #[test]
    fn a_vzeroupper_of_the_program_is_kept_and_counted() {
        let body = format!("{WRITE}    vzeroupper\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "call g@PLT",
                "ret"
            ]
        );
        // `void clean(void) { _mm256_zeroupper(); }`
        assert_eq!(
            placed("0 0", "    vzeroupper\n    ret\n"),
            ["vzeroupper", "ret"]
        );
        assert_eq!(
            placed("1 0", "    vzeroall\n    ret\n"),
            ["vzeroall", "ret"]
        );
    }

    #[test]
    fn a_call_without_a_marker_block_is_no_site() {
        // `__fentry__` with the wide parameter still in its register.
        let body = format!("    call __fentry__\n{READ}    ret\n");
        assert_eq!(
            placed("1 0", &body),
            ["call __fentry__", "vmovups %ymm0, (%rdi)", "ret"]
        );
        // The setup call of an inline retpoline: what follows it is the trap
        // of its speculation, and its `ret` is the jump to the callee, which
        // may take the wide register.
        let thunk = "    call .Lset\n.Lcap:\n    pause\n    lfence\n    jmp .Lcap\n.Lset:\n    \
                     movq %r10, (%rsp)\n    ret\n";
        let text = format!("f:\n    # LCCC_UPPER 0 0\n{WRITE}{thunk}");
        let mut asm = text.clone();
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 0);
        assert_eq!(asm, text);
        // A library routine called by name comes back as it was entered; the
        // return behind it is the site.
        let body = format!("{WRITE}    call memcpy@PLT\n    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "call memcpy@PLT",
                "vzeroupper",
                "ret"
            ]
        );
    }

    #[test]
    fn a_jump_out_of_the_function() {
        // The return thunk is the return.
        assert_eq!(
            placed("0 0", &format!("{WRITE}    jmp __x86_return_thunk\n")),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "jmp __x86_return_thunk"
            ]
        );
        // The peephole's sibling call: the block stayed where the call was,
        // and the jump says what it is.
        let converted = "    # LCCC_CALL_ARGS 1\n    # LCCC_CALL_FP 0\n    popq %rbx\n    jmp g@PLT\n    \
                         # LCCC_TAIL_UPPER 0\n";
        assert_eq!(
            placed("0 0", &format!("{READ}{converted}")),
            ["vmovups %ymm0, (%rdi)", "popq %rbx", "jmp g@PLT"]
        );
        assert_eq!(
            placed("1 0", &format!("{READ}{converted}")),
            [
                "vmovups %ymm0, (%rdi)",
                "popq %rbx",
                "vzeroupper",
                "jmp g@PLT"
            ]
        );
        assert_eq!(
            placed("0 0", &format!("{WRITE}{converted}")),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "popq %rbx",
                "jmp g@PLT"
            ]
        );
        let converted_wide = "    popq %rbx\n    jmp g@PLT\n    # LCCC_TAIL_UPPER 1\n";
        assert_eq!(
            placed("0 0", &format!("{WRITE}{converted_wide}")),
            ["vaddps %ymm1, %ymm2, %ymm3", "popq %rbx", "jmp g@PLT"]
        );
        // A jump this pass knows nothing about: left alone.
        assert_eq!(
            placed("0 0", &format!("{WRITE}    jmp elsewhere\n")),
            ["vaddps %ymm1, %ymm2, %ymm3", "jmp elsewhere"]
        );
        // A block that no call stands above says nothing of the jump.
        let orphan = "    # LCCC_CALL_ARGS 1\n    popq %rbx\n    jmp g@PLT\n";
        assert_eq!(
            placed("0 0", &format!("{WRITE}{orphan}")),
            ["vaddps %ymm1, %ymm2, %ymm3", "popq %rbx", "jmp g@PLT"]
        );
    }

    #[test]
    fn a_conditional_sibling_call() {
        let cond_tail =
            "    je g@PLT\n    # LCCC_TAIL_CALL\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_FP 0\n";
        // Entered clean: nothing.
        let body = format!("    testl %esi, %esi\n{cond_tail}{WRITE}{READ}    ret\n");
        assert_eq!(
            placed("0 1", &body),
            [
                "testl %esi, %esi",
                "je g@PLT",
                "vaddps %ymm1, %ymm2, %ymm3",
                "vmovups %ymm0, (%rdi)",
                "ret"
            ]
        );
        // Both ways are sites: behind the write, in front of the comparison.
        let body = format!("{WRITE}    testl %esi, %esi\n{cond_tail}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "testl %esi, %esi",
                "je g@PLT",
                "ret"
            ]
        );
        // The state arrives at a label by a conditional jump: at the site,
        // and above the comparison the jump fuses with.
        let body = format!(
            "{WRITE}    jne .L1\n{READ}    ret\n.L1:\n    testl %esi, %esi\n{cond_tail}    ret\n"
        );
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "jne .L1",
                "vmovups %ymm0, (%rdi)",
                "vzeroupper",
                "ret",
                ".L1:",
                "vzeroupper",
                "testl %esi, %esi",
                "je g@PLT",
                "ret"
            ]
        );
        // The way that goes on holds a wide register: the jump is taken
        // apart, and only the callee's side is cleaned.
        let body = format!(
            "    vmovups (%rdi), %ymm3\n    testl %esi, %esi\n{cond_tail}    vaddps %ymm3, %ymm3, \
             %ymm4\n    vmovups %ymm4, (%rdi)\n    ret\n"
        );
        let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n{body}");
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 2);
        assert_eq!(
            asm,
            "f:\n    # LCCC_UPPER 0 0\n    vmovups (%rdi), %ymm3\n    testl %esi, %esi\n    jne \
             .Lvzu_0\n    vzeroupper\n    jmp g@PLT\n    # LCCC_TAIL_CALL\n    # LCCC_CALL_ARGS 0\n    \
             # LCCC_CALL_FP 0\n.Lvzu_0:\n    vaddps %ymm3, %ymm3, %ymm4\n    vmovups %ymm4, (%rdi)\n    \
             vzeroupper\n    ret\n"
        );
        // ... under a number no label of an earlier run has.
        let mut asm = format!(".Lvzu_7:\nf:\n    # LCCC_UPPER 0 0\n{body}");
        place_vzeroupper(&mut asm, Markers::Keep);
        assert!(
            asm.contains("jne .Lvzu_8\n") && asm.contains("\n.Lvzu_8:\n"),
            "{asm}"
        );
        // A wide argument: nothing on the way out, the other way is cleaned.
        let wide = "    je g@PLT\n    # LCCC_TAIL_CALL\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER 1 0\n";
        assert_eq!(
            placed(
                "1 0",
                &format!("    vmovaps %ymm0, %ymm1\n    testl %esi, %esi\n{wide}    ret\n")
            ),
            [
                "vmovaps %ymm0, %ymm1",
                "testl %esi, %esi",
                "je g@PLT",
                "vzeroupper",
                "ret"
            ]
        );
        // A condition with no opposite is left as it is.
        let body = format!(
            "    vmovups (%rdi), %ymm3\n    jrcxz g@PLT\n    # LCCC_TAIL_CALL\n    # LCCC_CALL_ARGS 0\n    \
             vmovups %ymm3, (%rdi)\n    ret\n"
        );
        let lines = placed("0 1", &body);
        assert_eq!(
            lines,
            [
                "vmovups (%rdi), %ymm3",
                "jrcxz g@PLT",
                "vmovups %ymm3, (%rdi)",
                "ret"
            ]
        );
    }

    #[test]
    fn states_join_where_paths_do() {
        // An indirect jump inside the function reaches every label.
        let body = format!("{WRITE}    jmpq *%rax\n.L1:\n{CALL}    ret\n.L2:\n    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "jmpq *%rax",
                ".L1:",
                "vzeroupper",
                "call g@PLT",
                "ret",
                ".L2:",
                "vzeroupper",
                "ret"
            ]
        );
        // Code no path reaches is not given anything.
        let body = format!("{WRITE}    ud2\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            ["vaddps %ymm1, %ymm2, %ymm3", "ud2", "call g@PLT", "ret"]
        );
    }

    #[test]
    fn what_is_not_read_is_not_crossed() {
        // Inline assembly changes the state and is given nothing; the
        // instruction stands behind the region.
        let body = format!("#APP\n{WRITE}    call h\n#NO_APP\n{CALL}    ret\n");
        let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n{body}");
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 1);
        assert_eq!(
            asm,
            format!(
                "f:\n    # LCCC_UPPER 0 0\n#APP\n{WRITE}    call h\n#NO_APP\n    vzeroupper\n{CALL}    ret\n"
            )
        );
        // It may read a wide register: nothing moves in front of it.
        let body = format!("{WRITE}    movl $1, %edi\n#APP\n    nop\n#NO_APP\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "movl $1, %edi",
                "nop",
                "vzeroupper",
                "call g@PLT",
                "ret"
            ]
        );
        // Bytes put into the section are an instruction nobody read.
        let body = format!("{WRITE}    .byte 0xc5, 0xfc, 0x11, 0x07\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                ".byte 0xc5, 0xfc, 0x11, 0x07",
                "vzeroupper",
                "call g@PLT",
                "ret"
            ]
        );
        // A line table row and an alignment are nothing.
        let body = format!("{WRITE}    .loc 1 2 3\n    .p2align 4\n.L1:\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                ".loc 1 2 3",
                ".p2align 4",
                ".L1:",
                "call g@PLT",
                "ret"
            ]
        );
    }

    #[test]
    fn a_block_speaks_of_the_call_above_it_and_no_other() {
        // Behind the block of `g` stands the block of a call the peephole
        // made a jump of.  Each has one `# LCCC_CALL_ARGS`.
        let narrow_then_wide = "    call g@PLT\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_FP 0\n    \
                                # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER 1 0\n    jmp h@PLT\n    \
                                # LCCC_TAIL_UPPER 1\n";
        assert_eq!(
            placed("0 0", &format!("{WRITE}{narrow_then_wide}")),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "call g@PLT",
                "jmp h@PLT"
            ]
        );
        let wide_then_narrow = "    call g@PLT\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER 1 0\n    \
                                # LCCC_CALL_ARGS 0\n    # LCCC_CALL_FP 0\n    jmp h@PLT\n    \
                                # LCCC_TAIL_UPPER 0\n";
        assert_eq!(
            placed("0 0", &format!("{WRITE}{wide_then_narrow}")),
            [
                "vaddps %ymm1, %ymm2, %ymm3",
                "call g@PLT",
                "vzeroupper",
                "jmp h@PLT"
            ]
        );
        // The instruction goes behind the block, and in front of a marker
        // that brackets the next instruction.
        let body = format!(
            "    vmovups (%rsi), %ymm0\n{WIDE_CALL}    # LCCC_VOLATILE_BEGIN\n    movl $1, (%rdi)\n    \
             # LCCC_VOLATILE_END\n    ret\n"
        );
        let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n{body}");
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 1);
        assert!(
            asm.contains("# LCCC_CALL_UPPER 1 0\n    vzeroupper\n    # LCCC_VOLATILE_BEGIN\n"),
            "{asm}"
        );
    }

    #[test]
    fn the_peephole_reads_a_block_as_this_pass_does() {
        let lines = |text: &'static str| text.lines();
        assert!(!block_passes_wide_argument(lines(
            "    # LCCC_CALL_ARGS 2\n    # LCCC_CALL_FP 0\n    popq %rbx"
        )));
        assert!(block_passes_wide_argument(lines(
            "    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_FP 1\n    # LCCC_CALL_UPPER 1 0"
        )));
        assert!(!block_passes_wide_argument(lines(
            "    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER 0 1"
        )));
        // Illegible: wide.
        assert!(block_passes_wide_argument(lines(
            "    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER"
        )));
        // The next block is another call's.
        assert!(!block_passes_wide_argument(lines(
            "    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_ARGS 0\n    # LCCC_CALL_UPPER 1 0"
        )));
        // What is behind the block is not read.
        assert!(!block_passes_wide_argument(lines(
            "    # LCCC_CALL_ARGS 0\n    movl $1, %eax\n    # LCCC_CALL_UPPER 1 0"
        )));
        // The lines this pass writes are the lines it reads.
        assert_eq!(function_marker(true, false), "    # LCCC_UPPER 1 0");
        assert_eq!(call_marker(false, true), "    # LCCC_CALL_UPPER 0 1");
        assert_eq!(tail_marker(true), "    # LCCC_TAIL_UPPER 1");
        assert!(block_passes_wide_argument(
            ["    # LCCC_CALL_ARGS 0", &call_marker(true, false)].into_iter()
        ));
    }

    #[test]
    fn what_writes_an_upper_half() {
        let writes = |line: &str| {
            let (mnemonic, operands) = control_instruction(code_of(line));
            writes_upper(mnemonic, operands)
        };
        for line in [
            "vaddps %ymm1, %ymm2, %ymm3",
            "vmovaps %ymm0, %ymm15",
            "vmovdqu64 (%rsi), %zmm0",
            "vpbroadcastq %rax, %ymm0",
            "vinsertf128 $1, %xmm1, %ymm0, %ymm0",
            "vgatherdps %ymm2, (%rax,%ymm1,4), %ymm0",
            "vmovdqu8 %ymm1, %ymm0{%k1}{z}",
            "vpaddd (%rdi), %zmm1, %zmm2{%k2}",
            "vaddpd (%rax){1to8}, %zmm1, %zmm2",
            "vaddpd {rn-sae}, %zmm1, %zmm2, %zmm3",
            // Read only, and taken for a write: one `vzeroupper` too many.
            "vptest %ymm1, %ymm0",
        ] {
            assert!(writes(line), "{line}");
        }
        for line in [
            "vmovups %ymm0, (%rdi)",
            "vextractf128 $1, %ymm0, %xmm1",
            "vmovmskps %ymm0, %eax",
            "vpcmpeqd %ymm0, %ymm1, %k1",
            "vaddps %xmm1, %xmm2, %xmm3",
            "vmovdqu8 %xmm1, %xmm0{%k1}",
            "vmovaps %ymm16, %ymm17",
            "vmovdqu64 (%rsi), %zmm31",
            "addps %xmm1, %xmm0",
            "movq %rax, %xmm0",
            "vzeroupper",
            "ret",
            "movl $1, %eax  # %ymm0",
        ] {
            assert!(!writes(line), "{line}");
        }
        // A state image restored is a state this pass cannot read.
        let body = format!("    xrstor (%rdi)\n{CALL}    ret\n");
        assert_eq!(
            placed("0 0", &body),
            ["xrstor (%rdi)", "vzeroupper", "call g@PLT", "ret"]
        );
    }

    #[test]
    fn the_opposite_of_every_condition() {
        for (jump, opposite) in [
            ("jo", "jno"),
            ("jb", "jae"),
            ("jc", "jae"),
            ("jnae", "jae"),
            ("je", "jne"),
            ("jz", "jne"),
            ("jbe", "ja"),
            ("jna", "ja"),
            ("js", "jns"),
            ("jp", "jnp"),
            ("jpe", "jnp"),
            ("jl", "jge"),
            ("jnge", "jge"),
            ("jle", "jg"),
            ("jng", "jg"),
        ] {
            assert_eq!(negated_jump(jump), Some(opposite), "{jump}");
            // ... and back, to a spelling of the same condition.
            let back = negated_jump(opposite).unwrap();
            assert_eq!(negated_jump(back), Some(opposite), "{opposite}");
        }
        for jump in ["jmp", "jrcxz", "jecxz", "loop", "call", "j"] {
            assert_eq!(negated_jump(jump), None, "{jump}");
        }
    }

    #[test]
    fn a_second_run_changes_nothing() {
        for body in [
            format!(".L1:\n{CALL}{WRITE}    jl .L1\n    ret\n"),
            format!("    je .L1\n{WRITE}.L1:\n{CALL}    ret\n"),
            format!("{WRITE}    jne .L1\n{READ}    ret\n.L1:\n{CALL}    ret\n"),
            format!(
                "    vmovups (%rdi), %ymm3\n    testl %esi, %esi\n    je g@PLT\n    # LCCC_TAIL_CALL\n    \
                 # LCCC_CALL_ARGS 0\n    vmovups %ymm3, (%rdi)\n    ret\n"
            ),
        ] {
            let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n{body}");
            assert!(place_vzeroupper(&mut asm, Markers::Keep) > 0, "{body}");
            let once = asm.clone();
            assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 0, "{once}");
            assert_eq!(asm, once);
        }
    }

    #[test]
    fn every_function_of_the_text_is_placed_on_its_own() {
        let mut asm = format!(
            "a:\n    # LCCC_UPPER 0 0\n{WRITE}    ret\nb:\n{WRITE}    ret\nc:\n    # LCCC_UPPER 1 0\n{CALL}    ret\n"
        );
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 2);
        assert_eq!(
            asm.lines()
                .map(str::trim_ascii)
                .filter(|l| !l.starts_with('#'))
                .collect::<Vec<_>>(),
            [
                "a:",
                "vaddps %ymm1, %ymm2, %ymm3",
                "vzeroupper",
                "ret",
                "b:",
                "vaddps %ymm1, %ymm2, %ymm3",
                "ret",
                "c:",
                "vzeroupper",
                "call g@PLT",
                "ret"
            ]
        );
    }

    #[test]
    fn the_markers_are_taken_out_for_a_reader_that_does_not_know_them() {
        // IA-32: the marker stands behind every ordinary call.
        let call = "    call g\n    # LCCC_CALL_UPPER 0 0\n";
        let thunk = "    call __x86.get_pc_thunk.bx\n";
        let mut asm = format!(
            "f:\n    # LCCC_UPPER 1 0\n{thunk}    vmovups %ymm0, (%eax)\n{call}    addl $16, %esp\n    ret\ng:\n    \
             ret\n"
        );
        assert_eq!(place_vzeroupper(&mut asm, Markers::Strip), 1);
        assert_eq!(
            asm,
            "f:\n    call __x86.get_pc_thunk.bx\n    vmovups %ymm0, (%eax)\n    vzeroupper\n    call g\n    \
             addl $16, %esp\n    ret\ng:\n    ret\n"
        );
        // ... also where nothing is placed.
        let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n{call}    ret $4\n");
        assert_eq!(place_vzeroupper(&mut asm, Markers::Strip), 0);
        assert_eq!(asm, "f:\n    call g\n    ret $4\n");
        // `ret $4` is a return.
        let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n{WRITE}    ret $4\n");
        assert_eq!(place_vzeroupper(&mut asm, Markers::Strip), 1);
        assert_eq!(
            asm,
            "f:\n    vaddps %ymm1, %ymm2, %ymm3\n    vzeroupper\n    ret $4\n"
        );
    }

    #[test]
    fn a_register_cleared_wide_is_cleared_narrow() {
        for (wide, narrow) in [
            ("vpxor %ymm0, %ymm0, %ymm0", "vpxor %xmm0, %xmm0, %xmm0"),
            ("vpxor %ymm9, %ymm9, %ymm2", "vpxor %xmm2, %xmm2, %xmm2"),
            ("vpxor %ymm12, %ymm12, %ymm13", "vpxor %xmm0, %xmm0, %xmm13"),
            ("vpxor %ymm3, %ymm3, %ymm11", "vpxor %xmm3, %xmm3, %xmm11"),
            ("vpxord %zmm1, %zmm1, %zmm2", "vpxor %xmm1, %xmm1, %xmm2"),
            ("vpxorq %zmm17, %zmm17, %zmm3", "vpxor %xmm3, %xmm3, %xmm3"),
            ("vxorps %ymm3, %ymm3, %ymm3", "vxorps %xmm3, %xmm3, %xmm3"),
            ("vandnpd %zmm5, %zmm5, %zmm6", "vxorpd %xmm5, %xmm5, %xmm6"),
            ("vpsubd %ymm2, %ymm2, %ymm2", "vpxor %xmm2, %xmm2, %xmm2"),
            (
                "vpcmpgtq %ymm7, %ymm7, %ymm15",
                "vpxor %xmm7, %xmm7, %xmm15",
            ),
        ] {
            assert_eq!(
                narrowed_clear(&format!("    {wide}\n")).as_deref(),
                Some(format!("    {narrow}\n").as_str()),
                "{wide}"
            );
            assert_eq!(
                narrowed_clear(&format!("\t{wide}")).as_deref(),
                Some(format!("\t{narrow}").as_str())
            );
        }
        for line in [
            // Two registers: a result that depends on them.
            "vpxor %ymm1, %ymm2, %ymm3",
            // Narrow already.
            "vpxor %xmm0, %xmm0, %xmm0",
            // A register `vzeroupper` does not reach, and the VEX form
            // cannot name.
            "vpxord %zmm17, %zmm17, %zmm17",
            // Masked: not all of the register is written.
            "vpxord %zmm1, %zmm1, %zmm2{%k1}{z}",
            "vpxor (%rax), %ymm1, %ymm1",
            // Not a clear: twice the value, and all ones.
            "vpaddd %ymm1, %ymm1, %ymm1",
            "vpcmpeqd %ymm0, %ymm0, %ymm0",
            "vpxor %ymm1, %ymm1, %zmm1",
            "lock vpxor %ymm0, %ymm0, %ymm0",
            "vpxor %ymm0, %ymm0, %ymm0 # kept wide",
            "vzeroupper",
        ] {
            assert_eq!(narrowed_clear(&format!("    {line}\n")), None, "{line}");
        }
    }

    #[test]
    fn a_zero_fill_asks_for_nothing() {
        // The stores read a register that was written at 128 bits: no upper
        // half is in use, before them or behind.
        let fill = "    vpxor %ymm0, %ymm0, %ymm0\n    vmovdqu %ymm0, (%rdi)\n    vmovdqu %ymm0, 32(%rdi)\n";
        let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n{fill}{CALL}    ret\n");
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 0);
        assert_eq!(
            code_lines(&asm),
            [
                "vpxor %xmm0, %xmm0, %xmm0",
                "vmovdqu %ymm0, (%rdi)",
                "vmovdqu %ymm0, 32(%rdi)",
                "call g@PLT",
                "ret"
            ]
        );
        // A second run finds the text as it left it.
        let once = asm.clone();
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 0);
        assert_eq!(asm, once);
        // What a person wrote is not rewritten, and is the wide write it is.
        let mut asm = format!("f:\n    # LCCC_UPPER 0 0\n#APP\n{fill}#NO_APP\n{CALL}    ret\n");
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 1);
        assert!(asm.contains("vpxor %ymm0, %ymm0, %ymm0\n"), "{asm}");
        assert!(
            asm.contains("#NO_APP\n    vzeroupper\n    call g@PLT"),
            "{asm}"
        );
        // Nor is a function this pass does not place in.
        let text = format!("f:\n{fill}    ret\n");
        let mut asm = text.clone();
        assert_eq!(place_vzeroupper(&mut asm, Markers::Keep), 0);
        assert_eq!(asm, text);
    }

    // ── The pass against an interpreter, on random functions ────────────────
    //
    // The generator below writes a function as a list of lines it knows the
    // meaning of; the pass sees only the text.  The interpreter then runs the
    // text the pass returned, by the generator's meaning of each line and by
    // nothing the pass computed, and holds three things on every path:
    //
    // * no line reads the upper half of a register whose value a `vzeroupper`
    //   of the pass destroyed (a value the function made, was handed, or got
    //   back from a call, and that neither a call nor a `vzeroupper` of the
    //   program has destroyed since);
    // * every ordinary call and sibling call without a wide argument is
    //   entered clean, and no return without a wide result leaves the state
    //   this function made;
    // * on a path that ends, the instructions of the pass run no more often
    //   than they would placed at the sites alone.

    /// What a generated line does.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Op {
        /// A label, a comment, an instruction that touches no vector.
        Nothing,
        /// `vmovups (%rsi), %ymmN`.
        Write(usize),
        /// `vmovups %ymmN, (%rdi)`.
        Read(usize),
        /// `vpxor %ymmN, %ymmN, %ymmN`: a zero, which a `vzeroupper` cannot
        /// take anything from.
        Clear(usize),
        /// Reads whatever there is: inline assembly, bytes in the section.
        ReadsAll,
        Call {
            wide_args: bool,
            wide_ret: bool,
        },
        /// `call __fentry__`: preserves everything.
        UnknownCall,
        Vzeroupper,
        Jump(usize),
        Branch(usize),
        Return,
        Tail {
            wide_args: bool,
        },
        CondTail {
            wide_args: bool,
        },
        /// `jmpq *%rax`: to any label.
        Scatter,
        Trap,
    }

    struct Program {
        wide_in: bool,
        wide_ret: bool,
        /// The text of each line and what it does; a line of a marker block
        /// is `Nothing`.
        lines: Vec<(String, Op)>,
        labels: usize,
    }

    /// xorshift64*: the same programs on every run and every host.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() >> 33) as usize % n
        }

        fn chance(&mut self, of: usize) -> bool {
            self.below(of) == 0
        }
    }

    fn generate(random: &mut Random) -> Program {
        let labels = 1 + random.below(5);
        let mut lines: Vec<(String, Op)> = Vec::new();
        let mut push = |text: &str, op: Op| lines.push((format!("{text}\n"), op));
        let block = |push: &mut dyn FnMut(&str, Op), wide_args: bool, wide_ret: bool| {
            push("    # LCCC_CALL_ARGS 0", Op::Nothing);
            push("    # LCCC_CALL_FP 0", Op::Nothing);
            if wide_args || wide_ret {
                push(&call_marker(wide_args, wide_ret), Op::Nothing);
            }
        };
        for label in 0..labels {
            push(&format!(".L{label}:"), Op::Nothing);
            for _ in 0..random.below(5) {
                match random.below(16) {
                    0..=2 => {
                        let n = random.below(4);
                        push(&format!("    vmovups (%rsi), %ymm{n}"), Op::Write(n));
                    }
                    3..=5 => {
                        let n = random.below(4);
                        push(&format!("    vmovups %ymm{n}, (%rdi)"), Op::Read(n));
                    }
                    6 => push("    addq $1, %rax", Op::Nothing),
                    7 => {
                        let n = random.below(4);
                        push(
                            &format!("    vpxor %ymm{n}, %ymm{n}, %ymm{n}"),
                            Op::Clear(n),
                        );
                    }
                    8 | 9 => {
                        push(
                            "    call g@PLT",
                            Op::Call {
                                wide_args: false,
                                wide_ret: false,
                            },
                        );
                        block(&mut push, false, false);
                    }
                    10 => {
                        let wide_ret = random.chance(2);
                        push(
                            "    call g@PLT",
                            Op::Call {
                                wide_args: true,
                                wide_ret,
                            },
                        );
                        block(&mut push, true, wide_ret);
                    }
                    11 => {
                        push(
                            "    call g@PLT",
                            Op::Call {
                                wide_args: false,
                                wide_ret: true,
                            },
                        );
                        block(&mut push, false, true);
                    }
                    12 => push("    call __fentry__", Op::UnknownCall),
                    13 => push("    vzeroupper", Op::Vzeroupper),
                    14 => {
                        push("#APP", Op::Nothing);
                        push("    nop", Op::ReadsAll);
                        push("#NO_APP", Op::Nothing);
                    }
                    _ => push("    .byte 0x90", Op::ReadsAll),
                }
            }
            // How the block ends; the last one does not fall off the end.
            let last = label + 1 == labels;
            match random.below(if last { 9 } else { 14 }) {
                0 | 1 => push("    ret", Op::Return),
                2 => {
                    let to = random.below(labels);
                    push(&format!("    jmp .L{to}"), Op::Jump(to));
                }
                3 | 4 => {
                    let wide_args = random.chance(3);
                    push("    jmp h@PLT", Op::Tail { wide_args });
                    push("    # LCCC_TAIL_CALL", Op::Nothing);
                    block(&mut push, wide_args, false);
                }
                5 => {
                    let wide_args = random.chance(3);
                    push("    jmp h@PLT", Op::Tail { wide_args });
                    push(&tail_marker(wide_args), Op::Nothing);
                }
                6 => push("    jmpq *%rax", Op::Scatter),
                7 => push("    ud2", Op::Trap),
                8 => push("    jmp __x86_return_thunk", Op::Return),
                9 | 10 => {
                    let to = random.below(labels);
                    push("    testl %esi, %esi", Op::Nothing);
                    push(&format!("    jne .L{to}"), Op::Branch(to));
                }
                11 | 12 => {
                    let wide_args = random.chance(4);
                    push("    cmpl %esi, %edx", Op::Nothing);
                    push("    jb h@PLT", Op::CondTail { wide_args });
                    push("    # LCCC_TAIL_CALL", Op::Nothing);
                    block(&mut push, wide_args, false);
                }
                // Falls into the next block.
                _ => {}
            }
        }
        Program {
            wide_in: random.chance(3),
            wide_ret: random.chance(4),
            lines,
            labels,
        }
    }

    /// A line of the text the pass returned.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Out {
        /// Line `n` of the program, unchanged.
        Original(usize),
        /// A `vzeroupper` of the pass.
        Placed,
        /// A conditional sibling call taken apart (line `n` of the program):
        /// `jCC .Lvzu; vzeroupper; jmp callee`.  The three lines are one
        /// decision, so they are one line here: the last, which the block
        /// of the call stands behind.
        Split(usize),
        /// One of the first two lines of a split, or its label.
        Nothing,
    }

    /// Read the text against the program it was made from: every line is a
    /// line of the program, in order, or one of the few the pass writes.
    fn align(program: &Program, text: &str) -> Vec<Out> {
        let mut out = Vec::new();
        let mut next = 0;
        let lines: Vec<&str> = text.split_inclusive('\n').skip(2).collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            let written = program.lines.get(next).map(|(text, op)| match op {
                // Narrowed on the way.
                Op::Clear(_) => narrowed_clear(text).expect("a clear is narrowed"),
                _ => text.clone(),
            });
            if written.as_deref() == Some(line) {
                out.push(Out::Original(next));
                next += 1;
            } else if line == "    vzeroupper\n" {
                out.push(Out::Placed);
            } else if line.starts_with(SPLIT_LABEL) {
                out.push(Out::Nothing);
            } else {
                // The opposite jump of a split, then its two lines.
                assert!(line.contains(SPLIT_LABEL), "{line:?} in\n{text}");
                assert_eq!(lines[i + 1], "    vzeroupper\n", "{text}");
                assert_eq!(lines[i + 2], "    jmp h@PLT\n", "{text}");
                assert!(
                    matches!(program.lines[next].1, Op::CondTail { wide_args: false }),
                    "{text}"
                );
                out.push(Out::Nothing);
                out.push(Out::Nothing);
                out.push(Out::Split(next));
                next += 1;
                i += 2;
            }
            i += 1;
        }
        assert_eq!(
            next,
            program.lines.len(),
            "a line of the program is gone:\n{text}"
        );
        out
    }

    const INTACT: u8 = 0;
    /// Destroyed by the program itself, or never defined.
    const DEAD: u8 = 1;
    /// Destroyed by a `vzeroupper` of the pass.
    const TAKEN: u8 = 2;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct Machine {
        at: usize,
        registers: [u8; 4],
        /// `CLEAN`, `INHERITED` or `OWN`: one of them, this is one path.
        state: u8,
    }

    /// Where a path goes from a line, and what it found wrong there.
    enum Next {
        Lines(Vec<Machine>),
        Ends,
    }

    struct Interpreter<'a> {
        program: &'a Program,
        out: &'a [Out],
        /// Where each label of the program stands in `out`.
        label_at: Vec<usize>,
        /// Where each split resumes: behind its three lines and its block.
        text: &'a str,
    }

    impl Interpreter<'_> {
        fn new<'a>(program: &'a Program, out: &'a [Out], text: &'a str) -> Interpreter<'a> {
            let mut label_at = vec![usize::MAX; program.labels];
            let mut label = 0;
            for (i, line) in out.iter().enumerate() {
                if let Out::Original(n) = line {
                    if program.lines[*n].0.starts_with(".L") {
                        label_at[label] = i;
                        label += 1;
                    }
                }
            }
            Interpreter {
                program,
                out,
                label_at,
                text,
            }
        }

        fn fail(&self, what: &str, machine: &Machine) -> ! {
            panic!(
                "{what} at line {} of (wide_in {}, wide_ret {}):\n{}",
                machine.at + 2,
                self.program.wide_in,
                self.program.wide_ret,
                self.text
            );
        }

        fn read(&self, machine: &Machine, register: usize) {
            if machine.registers[register] == TAKEN {
                self.fail(
                    &format!("%ymm{register} is read after the pass zeroed it"),
                    machine,
                );
            }
        }

        fn leave_for_callee(&self, machine: &Machine, wide_args: bool) {
            if wide_args {
                self.read(machine, 0);
            } else if machine.state != CLEAN {
                self.fail("a callee without a wide argument is entered dirty", machine);
            }
        }

        /// Where the split on `out[at]` resumes: its label, the first line
        /// behind its block that is not the program's.
        fn resume_of_split(&self, at: usize) -> usize {
            (at + 1..self.out.len())
                .find(|&i| self.out[i] == Out::Nothing)
                .expect("a split has its label")
        }

        /// One line.  `taken` decides a line that goes two ways; `None` asks
        /// for both.
        fn step(&self, mut machine: Machine, taken: Option<bool>, placed: &mut usize) -> Next {
            let at = machine.at;
            let Some(line) = self.out.get(at) else {
                // Fell off the end of the function: generated programs do
                // not, a split's label may stand there.
                return Next::Ends;
            };
            machine.at += 1;
            let both = |machine: Machine, other: Machine| match taken {
                Some(true) => Next::Lines(vec![other]),
                Some(false) => Next::Lines(vec![machine]),
                None => Next::Lines(vec![machine, other]),
            };
            match *line {
                Out::Nothing => Next::Lines(vec![machine]),
                Out::Placed => {
                    *placed += 1;
                    for register in &mut machine.registers {
                        if *register == INTACT {
                            *register = TAKEN;
                        }
                    }
                    machine.state = CLEAN;
                    Next::Lines(vec![machine])
                }
                Out::Split(_) => {
                    // Taken: `vzeroupper`, then the callee, which takes no
                    // wide argument.  Not taken: on at the label.
                    let resume = Machine {
                        at: self.resume_of_split(at),
                        ..machine
                    };
                    match taken {
                        Some(true) => {
                            *placed += 1;
                            Next::Ends
                        }
                        Some(false) => Next::Lines(vec![resume]),
                        None => Next::Lines(vec![resume]),
                    }
                }
                Out::Original(n) => match self.program.lines[n].1 {
                    Op::Nothing | Op::UnknownCall => Next::Lines(vec![machine]),
                    Op::Write(register) => {
                        machine.registers[register] = INTACT;
                        machine.state = OWN;
                        Next::Lines(vec![machine])
                    }
                    Op::Read(register) => {
                        self.read(&machine, register);
                        Next::Lines(vec![machine])
                    }
                    Op::Clear(register) => {
                        // Written at 128 bits: the state is as it was.
                        machine.registers[register] = DEAD;
                        Next::Lines(vec![machine])
                    }
                    Op::ReadsAll => {
                        for register in 0..4 {
                            self.read(&machine, register);
                        }
                        Next::Lines(vec![machine])
                    }
                    Op::Vzeroupper => {
                        machine.registers = [DEAD; 4];
                        machine.state = CLEAN;
                        Next::Lines(vec![machine])
                    }
                    Op::Call {
                        wide_args,
                        wide_ret,
                    } => {
                        self.leave_for_callee(&machine, wide_args);
                        machine.registers = [DEAD; 4];
                        if wide_ret {
                            machine.registers[0] = INTACT;
                        }
                        machine.state = if wide_args || wide_ret { OWN } else { CLEAN };
                        Next::Lines(vec![machine])
                    }
                    Op::Jump(label) => Next::Lines(vec![Machine {
                        at: self.label_at[label],
                        ..machine
                    }]),
                    Op::Branch(label) => both(
                        machine,
                        Machine {
                            at: self.label_at[label],
                            ..machine
                        },
                    ),
                    Op::Return => {
                        if self.program.wide_ret {
                            self.read(&machine, 0);
                        } else if machine.state == OWN {
                            self.fail("a return leaves the state this function made", &machine);
                        }
                        Next::Ends
                    }
                    Op::Tail { wide_args } => {
                        self.leave_for_callee(&machine, wide_args);
                        Next::Ends
                    }
                    Op::CondTail { wide_args } => {
                        if taken != Some(false) {
                            self.leave_for_callee(&machine, wide_args);
                        }
                        match taken {
                            Some(true) => Next::Ends,
                            _ => Next::Lines(vec![machine]),
                        }
                    }
                    Op::Scatter => Next::Lines(
                        self.label_at
                            .iter()
                            .map(|&at| Machine { at, ..machine })
                            .collect(),
                    ),
                    Op::Trap => Next::Ends,
                },
            }
        }

        fn entry(&self) -> Machine {
            let mut registers = [DEAD; 4];
            if self.program.wide_in {
                registers[0] = INTACT;
            }
            Machine {
                at: 0,
                registers,
                state: if self.program.wide_in {
                    INHERITED
                } else {
                    CLEAN
                },
            }
        }

        /// Every state the function can be in, each once.
        fn explore(&self) -> usize {
            let mut seen = std::collections::HashSet::new();
            let mut work = vec![self.entry()];
            let mut placed = 0;
            while let Some(machine) = work.pop() {
                if !seen.insert(machine) {
                    continue;
                }
                if let Next::Lines(next) = self.step(machine, None, &mut placed) {
                    work.extend(next);
                }
            }
            seen.len()
        }

        /// One path, by the decisions of `random`: how often an instruction
        /// of the pass ran, when the path ended within `limit` lines.
        fn walk(&self, random: &mut Random, limit: usize) -> Option<usize> {
            let mut machine = self.entry();
            let mut placed = 0;
            for _ in 0..limit {
                // One decision per line that goes more than one way, drawn
                // whether or not the line is such a line here: both texts
                // of a program then make the same decisions.
                let two_ways = match self.out.get(machine.at) {
                    Some(Out::Original(n)) => matches!(
                        self.program.lines[*n].1,
                        Op::Branch(_) | Op::CondTail { .. } | Op::Scatter
                    ),
                    Some(Out::Split(_)) => true,
                    _ => false,
                };
                let draw = two_ways.then(|| random.next());
                let scatter = matches!(
                    self.out.get(machine.at),
                    Some(Out::Original(n)) if self.program.lines[*n].1 == Op::Scatter
                );
                let taken = draw.map(|draw| draw & 1 == 1);
                match self.step(machine, if scatter { None } else { taken }, &mut placed) {
                    Next::Ends => return Some(placed),
                    Next::Lines(next) => {
                        let pick = draw.map_or(0, |draw| (draw >> 8) as usize % next.len());
                        machine = next[pick];
                    }
                }
            }
            None
        }
    }

    #[test]
    fn random_functions_keep_every_value_and_enter_every_callee_clean() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let mut placed_total = 0;
        let mut states = 0;
        let mut split = 0;
        let mut ended = 0;
        let mut fewer = 0;
        for round in 0..6000 {
            let program = generate(&mut random);
            let body: String = program
                .lines
                .iter()
                .map(|(text, _)| text.as_str())
                .collect();
            let source = format!(
                "f:\n{}\n{body}",
                function_marker(program.wide_in, program.wide_ret)
            );

            let mut text = source.clone();
            placed_total += place(&mut text, Markers::Keep, true);
            split += text.matches("\n.Lvzu_").count();
            let out = align(&program, &text);
            let interpreter = Interpreter::new(&program, &out, &text);
            states += interpreter.explore();

            // A block stays behind its instruction.
            for (i, line) in out.iter().enumerate() {
                if let Out::Original(n) = line {
                    if program.lines[*n].0.starts_with("    # LCCC_") {
                        assert!(
                            matches!(out[i - 1], Out::Original(m) | Out::Split(m) if m + 1 == *n),
                            "a marker block is torn (round {round}):\n{text}"
                        );
                    }
                }
            }
            // Nothing stands inside an inline assembly region.
            assert!(
                !text.contains("#APP\n    vzeroupper") && !text.contains("nop\n    vzeroupper"),
                "{text}"
            );
            // A second run finds nothing to do.
            let mut again = text.clone();
            assert_eq!(
                place(&mut again, Markers::Keep, true),
                0,
                "round {round}:\n{text}"
            );
            assert_eq!(again, text);

            // Against the placement at the sites alone.
            let mut at_sites = source.clone();
            place(&mut at_sites, Markers::Keep, false);
            let out_at_sites = align(&program, &at_sites);
            let baseline = Interpreter::new(&program, &out_at_sites, &at_sites);
            baseline.explore();
            for path in 0..24 {
                let seed = 0x1234_5678_9abc_def1 ^ (round as u64) << 20 ^ path;
                let ahead = interpreter.walk(&mut Random(seed), 400);
                let sites = baseline.walk(&mut Random(seed), 400);
                if let (Some(ahead), Some(sites)) = (ahead, sites) {
                    ended += 1;
                    fewer += usize::from(ahead < sites);
                    assert!(
                        ahead <= sites,
                        "{ahead} instructions run where {sites} at the sites would (round {round}, path \
                         {path}):\n{text}\n--- at the sites:\n{at_sites}"
                    );
                }
            }
        }
        // The generator reaches what it is meant to reach (measured: 4,096
        // instructions placed, 324 jumps taken apart, 68,349 states, 130,519
        // paths that end, 401 of them with fewer instructions run than the
        // placement at the sites runs, none with more).
        assert!(placed_total > 3000, "{placed_total}");
        assert!(split > 200, "{split}");
        assert!(states > 50_000, "{states}");
        assert!(ended > 100_000, "{ended}");
        assert!(fewer > 300, "{fewer}");
    }
}
