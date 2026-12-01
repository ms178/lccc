//! x86 options that are a rule about the finished text.
//!
//! Some requests are not a way of generating code but a statement about
//! what may stand in it, and each is a line, a prefix or a few lines more:
//!
//! * `-mharden-sls=return|indirect-jmp|all`: an `int3` behind every return
//!   and every indirect jump. Neither falls through, so the byte behind it
//!   is never reached by the program; the processor reaches it when it
//!   runs ahead of an instruction it has not decoded as a jump yet
//!   (straight-line speculation), and then it stops there.
//! * `-mcld`: `cld` in front of every string instruction the compiler
//!   writes, for callers that do not keep the direction flag clear as the
//!   ABI has it.
//! * `-fcf-protection=branch`: the indirect jump of a `switch` is marked
//!   `notrack`. With indirect-branch tracking on, a tracked jump must land
//!   on an `endbr`; the case labels have none, here as in GCC, whose jump
//!   says so with this prefix (`-mno-cet-switch`, its default).
//! * `-mindirect-branch=thunk-extern|thunk|thunk-inline`: no indirect call
//!   or jump is left in the compiler's code.  One that reaches this module
//!   as `call *%eax` or `jmpq *%rax` goes through the thunk of its
//!   register; one whose target is in memory pushes it and goes through
//!   the thunk that takes its target from the stack (below).
//! * `-mfunction-return=thunk-extern|thunk|thunk-inline`: no `ret` is left
//!   either, but that of `__x86.get_pc_thunk.REG`.
//! * `thunk`: the thunks the code names are defined by the object that
//!   names them, each once, in a COMDAT section of its own, hidden: the
//!   linker keeps one copy and no other object sees it.
//! * `thunk-inline`: the thunk's instructions stand where the branch is.
//! * `-mindirect-branch-cs-prefix`: a CS prefix on a call or jump to a thunk
//!   for `%r8`-`%r15`.  It makes those sites six bytes, the length of the
//!   `lfence; call *%r11` a kernel may patch in instead.
//!
//! # Who writes the thunk branches
//!
//! The x86-64 code generator writes `call __x86_indirect_thunk_r10` and
//! `jmp __x86_return_thunk` itself for `thunk-extern` and `thunk`, and its
//! peephole knows those names.  Everything else is written as if no option
//! were given and is rewritten here:
//!
//! * all of IA-32's indirect branches.  That back end had no thunk for any
//!   of them, so `-m32 -mindirect-branch=thunk-extern` was accepted and
//!   changed nothing: `call *%eax` stood in a kernel that had asked for
//!   retpolines.  Its peephole reads a call's operand for what the call
//!   uses; `call __x86_indirect_thunk_eax` would be to it a call of a
//!   function that takes no register.
//! * x86-64's under `thunk-inline`.  The code generator used to write the
//!   thunk out, and the peephole took the jump form -- `call .L1`, the
//!   trap loop, `.L1: mov %rax, (%rsp); ret` -- for a call and a function
//!   return: the registers a computed goto's labels read were dead to it
//!   (`emit_retpoline_call`).
//! * all of IA-32's returns.  Its code generator wrote the thunk jumps
//!   itself, and its peephole took `jmp __x86_return_thunk_ecx` -- the
//!   return that pops arguments -- for a jump out of the function: nothing
//!   read `%eax` behind it, and the value a `fastcall` function returns
//!   was deleted as dead.
//! * what the code generators write without asking the option: the `call
//!   *%r11` of `__builtin_apply` and of `-finstrument-functions`, the `jmp
//!   *%rdx` of `__builtin_longjmp`, the `ret` of the helper routines that
//!   are emitted as text.  Each was a branch the option left out.
//!
//! A thunk's body is GCC 16.2's, instruction for instruction (`-m64`):
//!
//! ```text
//!   __x86_indirect_thunk_rax:        __x86_return_thunk:
//!       call  1f                         call  1f
//!   0:  pause                        0:  pause
//!       lfence                           lfence
//!       jmp   0b                         jmp   0b
//!   1:  mov   %rax, (%rsp)           1:  lea   8(%rsp), %rsp
//!       ret                              ret
//! ```
//!
//! The `call` pushes the address of the trap loop; the processor's return
//! predictor will send speculation there.  The real transfer overwrites
//! that slot with the target (or drops it) and returns.  IA-32 has the
//! same with `%esp` and a word of four, and `__x86_return_thunk_ecx` for
//! the return that pops its hidden argument: the return address is in
//! `%ecx` by then (`Site::function_return`).
//!
//! `__x86_indirect_thunk`, without a register, has the body of the return
//! thunk: it returns to the word under its own return address, which the
//! site pushed.  It is GCC's for a target in memory, and what GCC writes
//! there unless `-mindirect-branch-register` forbids it:
//!
//! ```text
//!       jmp   2f                     ; a call; a jump is the two
//!   1:  push  12(%esp)               ; lines at 1: alone
//!       jmp   __x86_indirect_thunk
//!   2:  call  1b
//! ```
//!
//! A kernel has the thunks of the registers and not this one, which is
//! why both code generators load the target of every indirect branch they
//! write under a thunk option.  The form is here for a branch that reaches
//! the text in memory all the same -- it is never left as it was.
//!
//! The rules are applied to the text every emitter and peephole has
//! finished with, so that none of them has to know the forms: they see
//! `ret` and `jmpq *.Ljt_3(,%rax,8)` as they always did. What a person
//! wrote in an `asm` statement, between `#APP` and `#NO_APP`, is not
//! touched: GCC leaves it alone too (measured, 16.2: `ret` inside an asm
//! statement gets no `int3` under `-mharden-sls=all`).
//!
//! Measured against GCC 16.2, `-m64` and `-m32`:
//!
//! | text | `-mharden-sls=` |
//! |---|---|
//! | `ret`, also the one of an inline retpoline | `int3` behind it under `return` and `all` |
//! | `jmp __x86_return_thunk` (`-mfunction-return=thunk-extern`, `thunk`) | nothing |
//! | the `ret` of a thunk's body, in the object or inline | `int3` behind it under `return` and `all` |
//! | `jmp *%rax`, `jmp *fp(%rip)`, `notrack jmp *.L4(,%rdi,8)` | `int3` behind it under `indirect-jmp` and `all` |
//! | `jmp __x86_indirect_thunk_rax` | `int3` behind it under `indirect-jmp` and `all` |
//! | `jmp ext`, `call *%rax`, `call ext` | nothing |
//!
//! Two returns get the trap here and none from GCC 16.2: `ret $4`, with
//! which an IA-32 function pops its hidden argument, and the `ret` of
//! `__x86.get_pc_thunk.bx`. GCC prints both without asking the option.
//! They are returns like any other, the kernel's `objtool --sls` asks for
//! the trap behind every return it finds, and a byte that is never
//! executed costs nothing, so the rule here has no exception.

/// What `-mharden-sls=` asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HardenSls {
    /// An `int3` behind every return.
    pub ret: bool,
    /// An `int3` behind every indirect jump.
    pub indirect_jmp: bool,
}

impl HardenSls {
    /// The value of `-mharden-sls=VALUE`, `None` for a value GCC does not
    /// have.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "none" => Self::default(),
            "return" => Self {
                ret: true,
                indirect_jmp: false,
            },
            "indirect-jmp" => Self {
                ret: false,
                indirect_jmp: true,
            },
            "all" => Self {
                ret: true,
                indirect_jmp: true,
            },
            _ => return None,
        })
    }
}

/// Where the thunk of `-mindirect-branch=` or of `-mfunction-return=` is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ThunkPlace {
    /// `keep`: there is none, the branch stays what the code generator
    /// wrote.
    #[default]
    Keep,
    /// `thunk-extern`: the program supplies it.
    Extern,
    /// `thunk`: every object that names it defines it.
    Object,
    /// `thunk-inline`: its instructions stand where the branch is.
    Inline,
}

impl ThunkPlace {
    /// The value of the option, as it is written.
    pub(crate) fn value(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Extern => "thunk-extern",
            Self::Object => "thunk",
            Self::Inline => "thunk-inline",
        }
    }

    /// Whether the compiler writes the thunk's instructions itself, in the
    /// object or at the branch.
    pub(crate) fn written_here(self) -> bool {
        matches!(self, Self::Object | Self::Inline)
    }
}

/// What the thunk options ask of the finished text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Thunks {
    /// `-mindirect-branch=`: where the thunk of an indirect call or jump
    /// is.
    pub indirect: ThunkPlace,
    /// `-mfunction-return=`: where the thunk of a return is.
    pub returns: ThunkPlace,
    /// `-mindirect-branch-cs-prefix`: a CS prefix on a call or jump to the
    /// thunk of `%r8`-`%r15`.
    pub cs_prefix: bool,
}

/// The rules to apply to one module's text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LateText {
    /// `-mharden-sls=`.
    pub sls: HardenSls,
    /// `-mcld`.
    pub cld: bool,
    /// `-fcf-protection=branch`: `notrack` on jump-table dispatch.
    pub notrack_tables: bool,
    /// The thunk options.
    pub thunks: Thunks,
    /// The text is IA-32: a word is four bytes and the stack pointer is
    /// `%esp`.  Read only where a thunk's body is written.
    pub ia32: bool,
}

impl LateText {
    fn is_noop(self) -> bool {
        Self {
            ia32: false,
            ..self
        } == Self::default()
    }
}

/// One line of the text, as the rules read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Line<'a> {
    /// Nothing the processor executes: a directive, a comment, a blank.
    Other,
    /// A label: another way in.
    Label,
    /// `ret`, `retq`, `retl`; the pop count if it has one, with its `$`.
    Return(Option<&'a str>),
    /// An indirect jump; the operand, with its `*`.
    IndirectJump(&'a str),
    /// An indirect call; the operand, with its `*`.
    IndirectCall(&'a str),
    /// A direct call of, or jump to, an indirect-branch thunk: its name.
    Thunk { name: &'a str, jump: bool },
    /// A jump to a return thunk: its name.
    ReturnThunk(&'a str),
    /// A string instruction under a repeat prefix.
    Repeated,
    /// `cld`.
    Cld,
    /// Any other instruction.
    Instruction,
}

/// What the name of every indirect-branch thunk of a register begins
/// with; the register follows.
const INDIRECT_THUNK: &str = "__x86_indirect_thunk_";
/// The indirect-branch thunk without a register: its target is the word on
/// top of the stack, pushed by the site.  GCC's name and protocol for a
/// target that is in memory.
const PUSHED_THUNK: &str = "__x86_indirect_thunk";
/// The return thunk.
const RETURN_THUNK: &str = "__x86_return_thunk";
/// The thunk of the IA-32 return that pops arguments: the return address
/// is in `%ecx`.
const RETURN_THUNK_ECX: &str = "__x86_return_thunk_ecx";

/// Whether the thunk `name` is the one of `%r8`-`%r15`: those calls are a
/// byte longer in the form a kernel patches in, and take the CS prefix.
fn thunk_of_extended_register(name: &str) -> bool {
    name.strip_prefix(INDIRECT_THUNK)
        .and_then(|reg| reg.strip_prefix('r'))
        .and_then(|number| number.parse::<u8>().ok())
        .is_some_and(|number| (8..=15).contains(&number))
}

/// The register the thunk `name` takes its target from, if it has one:
/// `__x86_indirect_thunk_REG`, `__x86_return_thunk_REG`.  The two without
/// one drop the word on top of the stack and return to the word under it.
fn thunk_register(name: &str) -> Option<&str> {
    name.strip_prefix(INDIRECT_THUNK)
        .or_else(|| name.strip_prefix(RETURN_THUNK)?.strip_prefix('_'))
}

/// What the unwind directives read so far say about the line at hand.
///
/// The rules below push and pop: a thunk's `call`, the word a site pushes
/// for it.  Where the canonical frame address is computed from the stack
/// pointer its offset has to follow, or an unwinder that stops on one of
/// those instructions reads the return address from the wrong word.  Where
/// it is computed from the frame pointer nothing may be said: an
/// adjustment would be applied to that register's offset.
#[derive(Default)]
struct Unwind {
    /// The line is inside a function that has unwind information.
    in_region: bool,
    /// The canonical frame address is the stack pointer plus an offset.
    from_stack_pointer: bool,
    /// What `.cfi_remember_state` saved of the field above.
    remembered: Vec<bool>,
    /// Some function of the module has unwind information, so a thunk the
    /// module defines has it too.
    module: bool,
}

impl Unwind {
    /// Read the directive `text`.
    fn read(&mut self, text: &str, ia32: bool) {
        let (name, operands) = match text.split_once(|c: char| c.is_ascii_whitespace()) {
            Some((name, rest)) => (name, rest.trim()),
            None => (text, ""),
        };
        let first = operands.split(',').next().unwrap_or("").trim();
        match name {
            ".cfi_startproc" => {
                self.in_region = true;
                self.module = true;
                self.from_stack_pointer = true;
                self.remembered.clear();
            }
            ".cfi_endproc" => self.in_region = false,
            ".cfi_def_cfa" | ".cfi_def_cfa_register" => {
                let register = first.trim_start_matches('%');
                let number = if ia32 { "4" } else { "7" };
                self.from_stack_pointer = matches!(register, "rsp" | "esp") || register == number;
            }
            ".cfi_remember_state" => self.remembered.push(self.from_stack_pointer),
            ".cfi_restore_state" => {
                if let Some(saved) = self.remembered.pop() {
                    self.from_stack_pointer = saved;
                }
            }
            // DW_CFA_def_cfa_expression: the address is computed some
            // other way (a realigned frame).
            ".cfi_escape" if matches!(first, "0x0f" | "0xf" | "15") => {
                self.from_stack_pointer = false;
            }
            _ => {}
        }
    }

    /// Whether the offset of the canonical frame address follows the
    /// stack pointer at the line at hand.
    fn follows_stack(&self) -> bool {
        self.in_region && self.from_stack_pointer
    }
}

/// The thunks of one module: the labels handed out so far, and the names
/// the object is to define with whether each is written yet.
#[derive(Default)]
struct Written {
    next_label: usize,
    definitions: std::collections::BTreeMap<String, bool>,
}

impl Written {
    fn label(&mut self) -> usize {
        self.next_label += 1;
        self.next_label - 1
    }

    /// The object is to define the thunk `name`.
    fn define(&mut self, name: &str) {
        if !self.definitions.contains_key(name) {
            self.definitions.insert(name.to_string(), false);
        }
    }
}

/// The instructions the thunk rules write in the place of a branch.
struct Site<'a> {
    out: &'a mut String,
    rules: LateText,
    /// The branch is inside a function that has unwind information.
    unwinds: bool,
    /// `Unwind::follows_stack` at the branch.
    follows_stack: bool,
    /// How far the stack pointer has moved since the unwind rule was last
    /// told: said in front of the next line, in one directive.
    unsaid: i64,
}

impl Drop for Site<'_> {
    fn drop(&mut self) {
        self.say_unsaid();
    }
}

impl<'a> Site<'a> {
    fn at(out: &'a mut String, rules: LateText, unwind: &Unwind) -> Self {
        Site {
            out,
            rules,
            unwinds: unwind.in_region,
            follows_stack: unwind.follows_stack(),
            unsaid: 0,
        }
    }

    /// A site in a function of its own that the rules write: its frame
    /// address follows the stack pointer if it has unwind information.
    fn alone(out: &'a mut String, rules: LateText, unwinds: bool) -> Self {
        Site {
            out,
            rules,
            unwinds,
            follows_stack: unwinds,
            unsaid: 0,
        }
    }

    fn say_unsaid(&mut self) {
        use std::fmt::Write as _;
        if self.unsaid != 0 {
            let _ = writeln!(self.out, "    .cfi_adjust_cfa_offset {}", self.unsaid);
            self.unsaid = 0;
        }
    }

    /// The size of a word, the stack pointer and the suffix of an
    /// instruction on a word.
    fn machine(&self) -> (i64, &'static str, char) {
        if self.rules.ia32 {
            (4, "%esp", 'l')
        } else {
            (8, "%rsp", 'q')
        }
    }

    fn line(&mut self, text: std::fmt::Arguments<'_>) {
        use std::fmt::Write as _;
        self.say_unsaid();
        let _ = writeln!(self.out, "    {text}");
    }

    fn label(&mut self, text: std::fmt::Arguments<'_>) {
        use std::fmt::Write as _;
        self.say_unsaid();
        let _ = writeln!(self.out, "{text}:");
    }

    /// An unwind directive of the function at hand, if it has any.
    fn unwind(&mut self, directive: &str) {
        if self.unwinds {
            self.line(format_args!("{directive}"));
        }
    }

    /// The stack pointer is `bytes` further from the canonical frame
    /// address from here on (nearer, if negative).
    fn moved(&mut self, bytes: i64) {
        if self.follows_stack {
            self.unsaid += bytes;
        }
    }

    /// The instructions of the thunk `name`.
    ///
    /// `name` -- `__x86_indirect_thunk_REG`, `__x86_indirect_thunk`,
    /// `__x86_return_thunk` or `__x86_return_thunk_REG` -- decides the
    /// instruction in front of the `ret`: a thunk with a register stores
    /// it over the return address its `call` pushed, one without drops
    /// that address and returns to the word under it.  `id` makes the two
    /// labels this module's own.
    ///
    /// With `more_follows`, code of the same function stands behind the
    /// `ret` and was never behind the thunk's push: the unwind rule is put
    /// back for it.
    fn thunk(&mut self, name: &str, id: usize, more_follows: bool) {
        let (word, sp, suffix) = self.machine();
        self.line(format_args!("call .Lthunk_set_{id}"));
        self.label(format_args!(".Lthunk_spec_{id}"));
        self.line(format_args!("pause"));
        self.line(format_args!("lfence"));
        self.line(format_args!("jmp .Lthunk_spec_{id}"));
        self.label(format_args!(".Lthunk_set_{id}"));
        self.moved(word);
        let register = thunk_register(name);
        match register {
            Some(register) => self.line(format_args!("mov{suffix} %{register}, ({sp})")),
            None => {
                self.line(format_args!("lea{suffix} {word}({sp}), {sp}"));
                self.moved(-word);
            }
        }
        self.line(format_args!("ret"));
        if self.rules.sls.ret {
            self.line(format_args!("int3"));
        }
        if register.is_some() && more_follows {
            self.moved(-word);
        }
    }

    /// A call of, or a jump to, the thunk `name` that somebody defines.
    fn branch_to_thunk(&mut self, name: &str, jump: bool) {
        let prefix = if self.rules.thunks.cs_prefix && thunk_of_extended_register(name) {
            "cs "
        } else {
            ""
        };
        let mnemonic = if jump { "jmp" } else { "call" };
        self.line(format_args!("{prefix}{mnemonic} {name}"));
        if jump && self.rules.sls.indirect_jmp {
            self.line(format_args!("int3"));
        }
    }

    /// The transfer to the target the thunk `name` reads, from a place
    /// that is not returned to: a jump to the thunk, or its instructions.
    fn transfer(&mut self, name: &str, written: &mut Written) {
        match self.rules.thunks.indirect {
            ThunkPlace::Inline => {
                let id = written.label();
                self.thunk(name, id, true);
            }
            place => {
                if place == ThunkPlace::Object {
                    written.define(name);
                }
                self.branch_to_thunk(name, true);
            }
        }
    }

    /// In place of the indirect call or jump of `operand`, the same
    /// transfer through a thunk.
    ///
    /// A target in a register goes through that register's thunk:
    ///
    /// ```text
    ///   call *%eax   ->   call __x86_indirect_thunk_eax
    ///   jmp  *%eax   ->   jmp  __x86_indirect_thunk_eax
    /// ```
    ///
    /// and, where the thunk is written at the site, a call is a call of
    /// the few lines that jump through it, so that the return address is
    /// the instruction behind the site:
    ///
    /// ```text
    ///       jmp   .Lthunk_out_0
    ///   .Lthunk_in_0:
    ///       (the thunk's instructions)
    ///   .Lthunk_out_0:
    ///       call  .Lthunk_in_0
    /// ```
    ///
    /// A target in memory needs no register: the site pushes it and goes
    /// through the thunk that returns to the word on top of the stack
    /// (GCC's `__x86_indirect_thunk` and its protocol).  In the call form
    /// the push stands behind the `call` of the site, a word further down
    /// the stack, so an operand that is addressed from the stack pointer
    /// is a word further up.
    fn indirect(&mut self, operand: &str, jump: bool, written: &mut Written) {
        let (word, sp, suffix) = self.machine();
        let target = operand.trim_start_matches('*').trim();
        let register = target
            .strip_prefix('%')
            .filter(|name| name.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        let name = match register {
            Some(register) => format!("{INDIRECT_THUNK}{register}"),
            None => PUSHED_THUNK.to_string(),
        };
        if jump {
            if register.is_none() {
                self.line(format_args!("push{suffix} {target}"));
                self.moved(word);
            }
            self.transfer(&name, written);
            if register.is_none() {
                self.moved(-word);
            }
            return;
        }
        if register.is_some() && self.rules.thunks.indirect != ThunkPlace::Inline {
            if self.rules.thunks.indirect == ThunkPlace::Object {
                written.define(&name);
            }
            self.branch_to_thunk(&name, false);
            return;
        }
        let id = written.label();
        self.line(format_args!("jmp .Lthunk_out_{id}"));
        self.label(format_args!(".Lthunk_in_{id}"));
        self.moved(word);
        if register.is_none() {
            let pushed = behind_a_push(target, sp, word);
            self.line(format_args!("push{suffix} {pushed}"));
            self.moved(word);
        }
        self.transfer(&name, written);
        self.moved(if register.is_none() { -2 * word } else { -word });
        self.label(format_args!(".Lthunk_out_{id}"));
        self.line(format_args!("call .Lthunk_in_{id}"));
    }

    /// In place of a return, the same return through the return thunk.
    ///
    /// A return that pops `pop` bytes of arguments has to drop them and
    /// still hand its return address to the thunk.  IA-32 only: no x86-64
    /// convention has the callee pop.
    ///
    /// With `through_ecx` the address travels in `%ecx`, which is GCC's
    /// form (16.2, `-m32 -mfunction-return=thunk-extern`, a function that
    /// returns a structure), unwind rule included:
    ///
    /// ```text
    ///     popl  %ecx                  .cfi_register 8, 1
    ///     leal  4(%esp), %esp         (the frame address is 4 under %esp)
    ///     jmp   __x86_return_thunk_ecx
    /// ```
    ///
    /// That is what the IA-32 code generator's own returns get: it says
    /// which functions leave `%ecx` free (`ret_pop_frees_ecx`).  Any other
    /// popping return -- of a function that returns a third word in `%ecx`,
    /// or one somebody else wrote -- moves its return address to the last
    /// word of the arguments instead and drops the rest, through no
    /// register that could carry part of the value, and goes through the
    /// thunk of an ordinary return.
    ///
    /// The return address is in the frame again for whatever stands behind
    /// the site: the rule for its column goes back to the function's first
    /// (`.cfi_restore`).
    fn function_return(&mut self, pop: i64, through_ecx: bool, written: &mut Written) {
        let (word, sp, suffix) = self.machine();
        let through_ecx = through_ecx && pop != 0 && self.rules.ia32;
        if through_ecx {
            self.line(format_args!("popl %ecx"));
            self.unwind(".cfi_register 8, 1");
            self.moved(-word);
            self.line(format_args!("leal {pop}(%esp), %esp"));
            self.moved(-pop);
        } else if pop != 0 {
            let accumulator = if self.rules.ia32 { "%eax" } else { "%rax" };
            self.line(format_args!("push{suffix} {accumulator}"));
            self.moved(word);
            self.line(format_args!("mov{suffix} {word}({sp}), {accumulator}"));
            self.line(format_args!(
                "mov{suffix} {accumulator}, {}({sp})",
                pop + word
            ));
            self.line(format_args!("pop{suffix} {accumulator}"));
            self.moved(-word);
            self.line(format_args!("lea{suffix} {pop}({sp}), {sp}"));
            self.moved(-pop);
        }
        let name = if through_ecx {
            RETURN_THUNK_ECX
        } else {
            RETURN_THUNK
        };
        match self.rules.thunks.returns {
            ThunkPlace::Inline => {
                let id = written.label();
                self.thunk(name, id, true);
            }
            place => {
                if place == ThunkPlace::Object {
                    written.define(name);
                }
                self.line(format_args!("jmp {name}"));
            }
        }
        if through_ecx {
            self.moved(pop + word);
            self.unwind(".cfi_restore 8");
        } else {
            self.moved(pop);
        }
    }
}

/// The memory operand `target` as it is addressed one push further down
/// the stack: a word further up if its base is the stack pointer, itself
/// otherwise.
fn behind_a_push(target: &str, sp: &str, word: i64) -> String {
    let Some((displacement, address)) = target.split_once('(') else {
        return target.to_string();
    };
    let base = address.split([',', ')']).next().unwrap_or("").trim();
    if base != sp {
        return target.to_string();
    }
    let displacement = displacement.trim();
    let moved = if displacement.is_empty() {
        word.to_string()
    } else if let Ok(number) = displacement.parse::<i64>() {
        (number + word).to_string()
    } else {
        format!("{displacement}+{word}")
    };
    format!("{moved}({address}")
}

/// The definition of the thunk `name`: a function of its own in a COMDAT
/// section, global so that the group has a signature and hidden so that no
/// other object binds to it -- as `__x86.get_pc_thunk.bx` is written.
fn thunk_definition(name: &str, id: usize, rules: LateText, unwind: bool) -> String {
    let mut out = format!(
        ".section .text.{name},\"axG\",@progbits,{name},comdat\n\
         .globl {name}\n\
         .hidden {name}\n\
         .type {name}, @function\n\
         {name}:\n"
    );
    if unwind {
        out.push_str(".cfi_startproc\n");
    }
    Site::alone(&mut out, rules, unwind).thunk(name, id, false);
    if unwind {
        out.push_str(".cfi_endproc\n");
    }
    out.push_str(&format!(".size {name}, .-{name}\n.text\n"));
    out
}

/// Whether `instruction` stores a register over the word on top of the
/// stack.  Directly in front of a `ret` that is the last step of a thunk
/// the x86-64 code generator wrote out at an indirect branch
/// (`-mindirect-branch=thunk-inline`): the `ret` is the branch, and is no
/// function return.  No other code stores over its own return address.
fn stores_over_the_return_address(instruction: &str) -> bool {
    let Some((mnemonic, operands)) = instruction.split_once(|c: char| c.is_ascii_whitespace())
    else {
        return false;
    };
    let Some((source, destination)) = operands.split_once(',') else {
        return false;
    };
    matches!(mnemonic, "mov" | "movq" | "movl")
        && source.trim().starts_with('%')
        && matches!(destination.trim(), "(%rsp)" | "(%esp)")
}

/// Whether the operand of an indirect call is part of a sequence a linker
/// reads and rewrites as a whole -- a TLS descriptor's call, the call of
/// `__tls_get_addr` through its GOT entry -- and so has to stay what it is
/// (GCC 16.2 leaves these as they are under every thunk option).
fn linker_owns_the_call(operand: &str) -> bool {
    operand.contains("@TLSCALL") || operand.contains("tls_get_addr")
}

/// Classify `line`. Only what the code generators write has to be read:
/// one statement a line, a mnemonic and its operands, no `;`.
fn classify(line: &str) -> Line<'_> {
    // `#` begins a comment wherever it stands; no instruction has a string
    // for an operand, and a directive is not read past its first byte.
    let text = line.split('#').next().unwrap_or(line).trim();
    if text.ends_with(':') {
        return Line::Label;
    }
    if text.is_empty() || text.starts_with('.') {
        return Line::Other;
    }
    let (mnemonic, operands) = match text.split_once(|c: char| c.is_ascii_whitespace()) {
        Some((mnemonic, rest)) => (mnemonic, rest.trim()),
        None => (text, ""),
    };
    match mnemonic {
        "ret" | "retq" | "retl" => Line::Return((!operands.is_empty()).then_some(operands)),
        "jmp" | "jmpq" | "jmpl" => {
            if operands.starts_with('*') {
                Line::IndirectJump(operands)
            } else if operands.starts_with(INDIRECT_THUNK) {
                Line::Thunk {
                    name: operands,
                    jump: true,
                }
            } else if operands == RETURN_THUNK
                || operands
                    .strip_prefix(RETURN_THUNK)
                    .is_some_and(|rest| rest.starts_with('_'))
            {
                Line::ReturnThunk(operands)
            } else {
                Line::Instruction
            }
        }
        "call" | "callq" | "calll" if operands.starts_with(INDIRECT_THUNK) => Line::Thunk {
            name: operands,
            jump: false,
        },
        "call" | "callq" | "calll" if operands.starts_with('*') => Line::IndirectCall(operands),
        "notrack" => match classify(operands) {
            branch @ (Line::IndirectJump(_) | Line::IndirectCall(_)) => branch,
            _ => Line::Instruction,
        },
        // A segment prefix in front of a thunk call or jump: the same
        // call or jump.
        "cs" => match classify(operands) {
            thunk @ Line::Thunk { .. } => thunk,
            _ => Line::Instruction,
        },
        "rep" | "repe" | "repz" | "repne" | "repnz" => Line::Repeated,
        "cld" => Line::Cld,
        _ => Line::Instruction,
    }
}

/// Whether the jump at `lines[at]` dispatches through a jump table: it
/// names the table, or the table is what follows it. Both back ends write
/// the table directly behind the jump that reads it (the peephole's
/// liveness reads it from there too).
///
/// What may stand between the jump and the table's section, and between
/// the section and the table's label, is what says nothing about either:
/// a comment, unwind and line information, an alignment. Anything else
/// (an instruction, a label, another section) ends the search, so that a
/// jump is never taken for a dispatch because a table follows somewhere.
fn dispatches_through_table(lines: &[&str], at: usize, operand: &str) -> bool {
    if operand.starts_with("*.Ljt_") {
        return true;
    }
    let says_something = |line: &&str| {
        !(line.is_empty()
            || line.starts_with('#')
            || line.starts_with(".cfi_")
            || line.starts_with(".loc ")
            || line.starts_with(".align")
            || line.starts_with(".p2align"))
    };
    let mut rest = lines[at + 1..]
        .iter()
        .map(|line| line.trim())
        .filter(says_something);
    rest.next()
        .is_some_and(|line| line.starts_with(".section .rodata"))
        && rest
            .next()
            .is_some_and(|line| line.starts_with(".Ljt_") && line.ends_with(':'))
}

/// Apply `rules` to the finished text of one module.
///
/// `ret_pop_frees_ecx` names the functions whose `ret $N` may hand its
/// return address to the thunk in `%ecx` (`CodegenState::ret_pop_frees_ecx`;
/// empty for x86-64, which has no such return).
pub(crate) fn apply(
    asm: String,
    rules: LateText,
    ret_pop_frees_ecx: &crate::common::fx_hash::FxHashSet<String>,
) -> String {
    if rules.is_noop() {
        return asm;
    }
    let lines: Vec<&str> = asm.lines().collect();
    let mut out = String::with_capacity(asm.len() + asm.len() / 16);
    let mut in_asm_statement = false;
    // Whether the instruction last written is a `cld` (labels between it
    // and here do not count: another way in may arrive with the flag set).
    let mut direction_clear = false;
    let mut unwind = Unwind::default();
    let mut written = Written::default();
    // The line is inside `__x86.get_pc_thunk.REG`.  Its `ret` is how the
    // thunk hands back the address it was called for, and stays one under
    // `-mfunction-return=` (GCC 16.2 writes it so too).
    let mut in_pc_thunk = false;
    // The line is inside a function of `ret_pop_frees_ecx`: behind its
    // label and in front of the next label that is not local.  Any other
    // name -- another function, a label somebody wrote inside this one --
    // ends it, and a popping return behind that keeps every register.
    let mut pop_frees_ecx = false;
    // The instruction in front of the line at hand, if nothing but
    // directives stands between the two.
    let mut previous = "";
    for (at, line) in lines.iter().enumerate() {
        let text = line.trim();
        if text == "#APP" {
            in_asm_statement = true;
            previous = "";
        } else if text == "#NO_APP" {
            in_asm_statement = false;
            direction_clear = false;
        }
        let kind = if in_asm_statement {
            Line::Other
        } else {
            classify(line)
        };
        if !in_asm_statement {
            if text.starts_with(".cfi_") {
                unwind.read(text, rules.ia32);
            } else if text.starts_with(".section .note.GNU-stack") {
                // The note is the last thing in a module: the definitions
                // stand in front of it.  (A thunk first named behind it is
                // defined at the end.)
                define_thunks(&mut out, &mut written, rules, unwind.module);
            }
        }
        if kind == Line::Label {
            let name = text.trim_end_matches(':');
            let local = name.starts_with(".L") || name.starts_with(|c: char| c.is_ascii_digit());
            if !local {
                in_pc_thunk = name.starts_with("__x86.get_pc_thunk.");
                pop_frees_ecx = ret_pop_frees_ecx.contains(name);
            }
        }
        if rules.cld && kind == Line::Repeated && !direction_clear {
            out.push_str("    cld\n");
        }
        let indent = &line[..line.len() - line.trim_start().len()];
        // What the rules write in the place of the line, if anything; the
        // line itself otherwise.
        let replaced = match kind {
            Line::IndirectCall(operand) | Line::IndirectJump(operand)
                if rules.thunks.indirect != ThunkPlace::Keep && !linker_owns_the_call(operand) =>
            {
                let jump = matches!(kind, Line::IndirectJump(_));
                Site::at(&mut out, rules, &unwind).indirect(operand, jump, &mut written);
                true
            }
            Line::Return(pop)
                if rules.thunks.returns != ThunkPlace::Keep
                    && !in_pc_thunk
                    && !stores_over_the_return_address(previous) =>
            {
                // A count that is no number is nothing a code generator
                // writes; the return is left as it is.
                match pop.map_or(Some(0), |count| count.trim_start_matches('$').parse().ok()) {
                    Some(pop) => {
                        Site::at(&mut out, rules, &unwind).function_return(
                            pop,
                            pop_frees_ecx,
                            &mut written,
                        );
                        true
                    }
                    None => false,
                }
            }
            Line::IndirectJump(operand)
                if rules.notrack_tables
                    && !text.starts_with("notrack")
                    && dispatches_through_table(&lines, at, operand) =>
            {
                out.push_str(indent);
                out.push_str("notrack ");
                out.push_str(text);
                out.push('\n');
                if rules.sls.indirect_jmp {
                    out.push_str("    int3\n");
                }
                true
            }
            Line::ReturnThunk(name) if rules.thunks.returns == ThunkPlace::Inline => {
                let id = written.label();
                Site::at(&mut out, rules, &unwind).thunk(name, id, true);
                true
            }
            Line::Thunk { name, jump }
                if rules.thunks.cs_prefix
                    && !text.starts_with("cs ")
                    && thunk_of_extended_register(name) =>
            {
                Site::at(&mut out, rules, &unwind).branch_to_thunk(name, jump);
                if rules.thunks.indirect == ThunkPlace::Object {
                    written.define(name);
                }
                true
            }
            _ => false,
        };
        if !replaced {
            out.push_str(line);
            out.push('\n');
            match kind {
                Line::Thunk { name, .. } if rules.thunks.indirect == ThunkPlace::Object => {
                    written.define(name);
                }
                Line::ReturnThunk(name) if rules.thunks.returns == ThunkPlace::Object => {
                    written.define(name);
                }
                _ => {}
            }
            let trap = match kind {
                Line::Return(_) => rules.sls.ret,
                Line::IndirectJump(_) | Line::Thunk { jump: true, .. } => rules.sls.indirect_jmp,
                _ => false,
            };
            if trap {
                out.push_str("    int3\n");
            }
        }
        match kind {
            Line::Cld => direction_clear = true,
            Line::Other => {}
            _ => direction_clear = false,
        }
        match kind {
            Line::Other => {}
            Line::Label => previous = "",
            _ => previous = text,
        }
    }
    define_thunks(&mut out, &mut written, rules, unwind.module);
    out
}

/// Write the definition of every thunk the object is to define that has
/// none yet.
fn define_thunks(out: &mut String, written: &mut Written, rules: LateText, unwind: bool) {
    let pending: Vec<String> = written
        .definitions
        .iter()
        .filter(|(_, defined)| !**defined)
        .map(|(name, _)| name.clone())
        .collect();
    for name in pending {
        let id = written.label();
        out.push_str(&thunk_definition(&name, id, rules, unwind));
        written.definitions.insert(name, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fx_hash::FxHashSet;

    /// The rules on a text none of whose functions frees `%ecx` at a
    /// popping return: every test but the ones of that return.
    fn apply(asm: String, rules: LateText) -> String {
        super::apply(asm, rules, &FxHashSet::default())
    }

    const ALL: HardenSls = HardenSls {
        ret: true,
        indirect_jmp: true,
    };

    fn sls(text: &str, sls: HardenSls) -> String {
        apply(
            text.to_string(),
            LateText {
                sls,
                ..LateText::default()
            },
        )
    }

    #[test]
    fn the_values_of_the_option_are_gccs() {
        assert_eq!(HardenSls::parse("none"), Some(HardenSls::default()));
        assert_eq!(HardenSls::parse("all"), Some(ALL));
        assert_eq!(
            HardenSls::parse("return"),
            Some(HardenSls {
                ret: true,
                indirect_jmp: false
            })
        );
        assert_eq!(
            HardenSls::parse("indirect-jmp"),
            Some(HardenSls {
                ret: false,
                indirect_jmp: true
            })
        );
        for unknown in ["", "ret", "indirect", "All", "return,indirect-jmp"] {
            assert_eq!(HardenSls::parse(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn nothing_asked_changes_nothing() {
        let text = "f:\n    rep movsb\n    jmpq *.Ljt_0(,%rax,8)\n    ret\n";
        assert_eq!(apply(text.to_string(), LateText::default()), text);
    }

    /// Every form of return either back end writes, and GCC's table of
    /// what does and does not get a trap.
    #[test]
    fn a_trap_stands_behind_every_return_and_indirect_jump() {
        let text = "f:\n    ret\n    retq\n    retl\n    ret $4\n    jmp __x86_return_thunk\n\
                    \x20   jmpq *%r10\n    jmp *fp(%rip)\n    jmp *.Ljt_0(, %eax, 4)\n\
                    \x20   notrack jmpq *.Ljt_1(,%rax,8)\n    jmp __x86_indirect_thunk_r10\n\
                    \x20   jmp ext\n    call *%rax\n    call ext\n    jne .LBB3\n";
        assert_eq!(
            sls(text, ALL),
            "f:\n    ret\n    int3\n    retq\n    int3\n    retl\n    int3\n    ret $4\n    int3\n\
             \x20   jmp __x86_return_thunk\n\
             \x20   jmpq *%r10\n    int3\n    jmp *fp(%rip)\n    int3\n\
             \x20   jmp *.Ljt_0(, %eax, 4)\n    int3\n\
             \x20   notrack jmpq *.Ljt_1(,%rax,8)\n    int3\n\
             \x20   jmp __x86_indirect_thunk_r10\n    int3\n\
             \x20   jmp ext\n    call *%rax\n    call ext\n    jne .LBB3\n"
        );
        let returns = sls(
            text,
            HardenSls {
                ret: true,
                indirect_jmp: false,
            },
        );
        assert_eq!(returns.matches("int3").count(), 4);
        assert!(returns.contains("    jmpq *%r10\n    jmp *fp(%rip)\n"));
        let jumps = sls(
            text,
            HardenSls {
                ret: false,
                indirect_jmp: true,
            },
        );
        assert_eq!(jumps.matches("int3").count(), 5);
        assert!(jumps.starts_with("f:\n    ret\n    retq\n"));
    }

    /// The marker the code generator leaves behind a sibling call stays
    /// behind the trap: the trap belongs to the jump.
    #[test]
    fn the_trap_is_the_line_behind_the_jump() {
        assert_eq!(
            sls("    jmpq *%r10\n    # LCCC_TAIL_CALL\n.size f, .-f\n", ALL),
            "    jmpq *%r10\n    int3\n    # LCCC_TAIL_CALL\n.size f, .-f\n"
        );
    }

    #[test]
    fn what_a_person_wrote_is_left_alone() {
        let text =
            "f:\n#APP\n    jmp 1f\n    ret\n    rep movsb\n    jmp *%rax\n1:\n#NO_APP\n    ret\n";
        assert_eq!(
            apply(
                text.to_string(),
                LateText {
                    sls: ALL,
                    cld: true,
                    notrack_tables: true,
                    ..LateText::default()
                }
            ),
            "f:\n#APP\n    jmp 1f\n    ret\n    rep movsb\n    jmp *%rax\n1:\n#NO_APP\n    ret\n    int3\n"
        );
    }

    #[test]
    fn labels_directives_and_names_that_begin_alike_are_no_returns() {
        let text =
            "ret:\n    .size ret, .-ret\n    retract %eax\n    # ret\n    jmp retq\n    call ret\n";
        assert_eq!(sls(text, ALL), text);
    }

    #[test]
    fn a_comment_behind_a_statement_is_not_part_of_it() {
        assert_eq!(
            sls(
                "    ret  # leaves: f\nf:  # entry\n    jmp *%rax # tail\n",
                ALL
            ),
            "    ret  # leaves: f\n    int3\nf:  # entry\n    jmp *%rax # tail\n    int3\n"
        );
        assert_eq!(
            cld("    cld\nf:  # entry\n    rep movsb # copy\n"),
            "    cld\nf:  # entry\n    cld\n    rep movsb # copy\n"
        );
    }

    fn cld(text: &str) -> String {
        apply(
            text.to_string(),
            LateText {
                cld: true,
                ..LateText::default()
            },
        )
    }

    #[test]
    fn the_direction_flag_is_cleared_in_front_of_every_string_instruction() {
        assert_eq!(
            cld("f:\n    movq %rdx, %rcx\n    rep movsb\n    rep stosb\n    ret\n"),
            "f:\n    movq %rdx, %rcx\n    cld\n    rep movsb\n    cld\n    rep stosb\n    ret\n"
        );
        for prefix in ["rep", "repe", "repz", "repne", "repnz"] {
            assert_eq!(
                cld(&format!("    {prefix} cmpsb\n")),
                format!("    cld\n    {prefix} cmpsb\n")
            );
        }
        // Not a prefix: a mnemonic that begins with one.
        assert_eq!(cld("    repair %eax\n"), "    repair %eax\n");
    }

    /// The i686 back end writes its own `cld` at two sites; it is not
    /// written twice. A label between the two ends that: another jump may
    /// arrive there.
    #[test]
    fn a_cld_already_there_is_not_repeated() {
        assert_eq!(cld("    cld\n    rep movsb\n"), "    cld\n    rep movsb\n");
        assert_eq!(
            cld("    cld\n    # comment\n    .loc 1 2 3\n    rep movsb\n"),
            "    cld\n    # comment\n    .loc 1 2 3\n    rep movsb\n"
        );
        assert_eq!(
            cld("    cld\n.LBB2:\n    rep movsb\n"),
            "    cld\n.LBB2:\n    cld\n    rep movsb\n"
        );
        assert_eq!(
            cld("    cld\n    movl %eax, %ecx\n    rep movsb\n"),
            "    cld\n    movl %eax, %ecx\n    cld\n    rep movsb\n"
        );
        assert_eq!(
            cld("    cld\n#APP\n    std\n#NO_APP\n    rep movsb\n"),
            "    cld\n#APP\n    std\n#NO_APP\n    cld\n    rep movsb\n"
        );
    }

    fn notrack(text: &str) -> String {
        apply(
            text.to_string(),
            LateText {
                notrack_tables: true,
                ..LateText::default()
            },
        )
    }

    /// Both shapes of dispatch: through the table's name, and through a
    /// register loaded from the table that follows.
    #[test]
    fn the_jump_of_a_switch_is_not_tracked() {
        assert_eq!(
            notrack(
                "    jmpq *.Ljt_0(,%rdi,8)\n.section .rodata\n.align 8\n.Ljt_0:\n    .quad .LBB6\n"
            ),
            "    notrack jmpq *.Ljt_0(,%rdi,8)\n.section .rodata\n.align 8\n.Ljt_0:\n    .quad .LBB6\n"
        );
        assert_eq!(
            notrack(
                "    leaq .Ljt_2(%rip), %rcx\n    movslq (%rcx,%rax,4), %rdx\n    addq %rcx, %rdx\n\
                 \x20   jmpq *%rdx\n.section .rodata\n.align 4\n.Ljt_2:\n    .long .LBB1 - .Ljt_2\n"
            ),
            "    leaq .Ljt_2(%rip), %rcx\n    movslq (%rcx,%rax,4), %rdx\n    addq %rcx, %rdx\n\
             \x20   notrack jmpq *%rdx\n.section .rodata\n.align 4\n.Ljt_2:\n    .long .LBB1 - .Ljt_2\n"
        );
        assert_eq!(
            notrack("    jmp *.Ljt_4(, %eax, 4)\n"),
            "    notrack jmp *.Ljt_4(, %eax, 4)\n"
        );
    }

    /// Unwind and line information between the jump and its table does
    /// not hide the table: a jump left tracked would fault.
    #[test]
    fn unwind_and_line_information_do_not_hide_the_table() {
        assert_eq!(
            notrack(
                "    jmpq *%rdx\n    .cfi_def_cfa_offset 16\n    .loc 1 7 3\n    # note\n\
                 .section .rodata\n.align 4\n    .cfi_remember_state\n.Ljt_2:\n"
            ),
            "    notrack jmpq *%rdx\n    .cfi_def_cfa_offset 16\n    .loc 1 7 3\n    # note\n\
             .section .rodata\n.align 4\n    .cfi_remember_state\n.Ljt_2:\n"
        );
        // An instruction, a label or another section in between: not the
        // jump's table.
        for text in [
            "    jmpq *%rdx\n    nop\n.section .rodata\n.align 4\n.Ljt_2:\n",
            "    jmpq *%rdx\n.LBB4:\n.section .rodata\n.align 4\n.Ljt_2:\n",
            "    jmpq *%rdx\n.section .text.cold\n.section .rodata\n.align 4\n.Ljt_2:\n",
            "    jmpq *%rdx\n.section .rodata\n.Lstr_1:\n.Ljt_2:\n",
        ] {
            assert_eq!(notrack(text), text);
        }
    }

    /// A sibling call and a computed goto are tracked: their targets
    /// carry an `endbr`. So is a jump behind which other read-only data
    /// stands.
    #[test]
    fn every_other_indirect_jump_stays_tracked() {
        for text in [
            "    jmpq *%r10\n    # LCCC_TAIL_CALL\n.size f, .-f\n",
            "    jmpq *%rax\n.LBB15:\n    endbr64\n",
            "    jmpq *%rax\n.section .rodata\n.align 8\n.Lstr_0:\n    .asciz \"x\"\n",
            "    jmp __x86_indirect_thunk_rdx\n.section .rodata\n.align 4\n.Ljt_2:\n",
            "    notrack jmpq *.Ljt_0(,%rdi,8)\n",
            "    call *.Ljt_0(,%rdi,8)\n",
        ] {
            assert_eq!(notrack(text), text);
        }
    }

    #[test]
    fn the_three_rules_compose() {
        assert_eq!(
            apply(
                "    rep movsb\n    jmpq *.Ljt_0(,%rdi,8)\n.section .rodata\n".to_string(),
                LateText {
                    sls: ALL,
                    cld: true,
                    notrack_tables: true,
                    ..LateText::default()
                }
            ),
            "    cld\n    rep movsb\n    notrack jmpq *.Ljt_0(,%rdi,8)\n    int3\n.section .rodata\n"
        );
    }

    // ── thunks ──────────────────────────────────────────────────────────────

    fn thunks(text: &str, thunks: Thunks, ia32: bool) -> String {
        apply(
            text.to_string(),
            LateText {
                thunks,
                ia32,
                ..LateText::default()
            },
        )
    }

    const DEFINE: Thunks = Thunks {
        indirect: ThunkPlace::Object,
        returns: ThunkPlace::Object,
        cs_prefix: false,
    };

    /// The object defines each thunk it names, once, in the order of the
    /// names, in front of the stack note; the sites are untouched.
    #[test]
    fn every_thunk_the_text_names_is_defined_once() {
        let text = "f:\n    call __x86_indirect_thunk_r10\n    jmp __x86_return_thunk\n\
                    g:\n    jmp __x86_indirect_thunk_rax\n    call __x86_indirect_thunk_r10\n\
                    \x20   jmp __x86_return_thunk\n.section .note.GNU-stack,\"\",@progbits\n";
        let out = thunks(text, DEFINE, false);
        let (code, rest) = out.split_at(text.find(".section .note").unwrap());
        assert_eq!(code, &text[..code.len()], "the sites are as they were");
        assert_eq!(
            rest,
            "\
.section .text.__x86_indirect_thunk_r10,\"axG\",@progbits,__x86_indirect_thunk_r10,comdat
.globl __x86_indirect_thunk_r10
.hidden __x86_indirect_thunk_r10
.type __x86_indirect_thunk_r10, @function
__x86_indirect_thunk_r10:
    call .Lthunk_set_0
.Lthunk_spec_0:
    pause
    lfence
    jmp .Lthunk_spec_0
.Lthunk_set_0:
    movq %r10, (%rsp)
    ret
.size __x86_indirect_thunk_r10, .-__x86_indirect_thunk_r10
.text
.section .text.__x86_indirect_thunk_rax,\"axG\",@progbits,__x86_indirect_thunk_rax,comdat
.globl __x86_indirect_thunk_rax
.hidden __x86_indirect_thunk_rax
.type __x86_indirect_thunk_rax, @function
__x86_indirect_thunk_rax:
    call .Lthunk_set_1
.Lthunk_spec_1:
    pause
    lfence
    jmp .Lthunk_spec_1
.Lthunk_set_1:
    movq %rax, (%rsp)
    ret
.size __x86_indirect_thunk_rax, .-__x86_indirect_thunk_rax
.text
.section .text.__x86_return_thunk,\"axG\",@progbits,__x86_return_thunk,comdat
.globl __x86_return_thunk
.hidden __x86_return_thunk
.type __x86_return_thunk, @function
__x86_return_thunk:
    call .Lthunk_set_2
.Lthunk_spec_2:
    pause
    lfence
    jmp .Lthunk_spec_2
.Lthunk_set_2:
    leaq 8(%rsp), %rsp
    ret
.size __x86_return_thunk, .-__x86_return_thunk
.text
.section .note.GNU-stack,\"\",@progbits
"
        );
    }

    /// Each option defines its own thunks and no others: `thunk-extern`
    /// for the one leaves that one to the program.
    #[test]
    fn the_two_options_define_their_own_thunks() {
        let text = "f:\n    call __x86_indirect_thunk_r10\n    jmp __x86_return_thunk\n";
        let only_indirect = thunks(
            text,
            Thunks {
                indirect: ThunkPlace::Object,
                ..Thunks::default()
            },
            false,
        );
        assert!(only_indirect.contains("\n__x86_indirect_thunk_r10:\n"));
        assert!(!only_indirect.contains("\n__x86_return_thunk:\n"));
        let only_return = thunks(
            text,
            Thunks {
                returns: ThunkPlace::Object,
                ..Thunks::default()
            },
            false,
        );
        assert!(only_return.contains("\n__x86_return_thunk:\n"));
        assert!(!only_return.contains("\n__x86_indirect_thunk_r10:\n"));
        // Neither: the text is the program's to link.
        assert_eq!(
            apply(
                text.to_string(),
                LateText {
                    cld: true,
                    ..LateText::default()
                }
            ),
            text
        );
    }

    /// With unwind tables a definition has them, and the rule follows the
    /// stack pointer across the push; the trap of `-mharden-sls=return`
    /// stands behind the thunk's `ret` as behind any other.
    #[test]
    fn a_definition_unwinds_and_traps_like_the_module() {
        let text = "f:\n.cfi_startproc\n    jmp __x86_return_thunk\n.cfi_endproc\n\
                    g:\n.cfi_startproc\n    jmp __x86_indirect_thunk_rdx\n.cfi_endproc\n";
        let out = apply(
            text.to_string(),
            LateText {
                sls: HardenSls {
                    ret: true,
                    indirect_jmp: false,
                },
                thunks: DEFINE,
                ..LateText::default()
            },
        );
        assert!(
            out.ends_with(
                "\
__x86_indirect_thunk_rdx:
.cfi_startproc
    call .Lthunk_set_0
.Lthunk_spec_0:
    pause
    lfence
    jmp .Lthunk_spec_0
.Lthunk_set_0:
    .cfi_adjust_cfa_offset 8
    movq %rdx, (%rsp)
    ret
    int3
.cfi_endproc
.size __x86_indirect_thunk_rdx, .-__x86_indirect_thunk_rdx
.text
.section .text.__x86_return_thunk,\"axG\",@progbits,__x86_return_thunk,comdat
.globl __x86_return_thunk
.hidden __x86_return_thunk
.type __x86_return_thunk, @function
__x86_return_thunk:
.cfi_startproc
    call .Lthunk_set_1
.Lthunk_spec_1:
    pause
    lfence
    jmp .Lthunk_spec_1
.Lthunk_set_1:
    .cfi_adjust_cfa_offset 8
    leaq 8(%rsp), %rsp
    .cfi_adjust_cfa_offset -8
    ret
    int3
.cfi_endproc
.size __x86_return_thunk, .-__x86_return_thunk
.text
"
            ),
            "{out}"
        );
        // The jump to the return thunk itself gets no trap (GCC's table).
        assert!(out.starts_with("f:\n.cfi_startproc\n    jmp __x86_return_thunk\n.cfi_endproc\n"));
    }

    /// `-mfunction-return=thunk-inline`: the thunk stands where the return
    /// was, with labels of its own at each site, unwind adjustments only
    /// where the function has unwind information, and nothing is defined.
    #[test]
    fn an_inline_return_thunk_stands_where_the_return_was() {
        let inline = Thunks {
            returns: ThunkPlace::Inline,
            ..Thunks::default()
        };
        let text = "f:\n.cfi_startproc\n    addl $1, %eax\n    jmp __x86_return_thunk\n.LBB2:\n\
                    \x20   jmp __x86_return_thunk\n.cfi_endproc\ng:\n    jmp __x86_return_thunk\n";
        assert_eq!(
            thunks(text, inline, false),
            "\
f:
.cfi_startproc
    addl $1, %eax
    call .Lthunk_set_0
.Lthunk_spec_0:
    pause
    lfence
    jmp .Lthunk_spec_0
.Lthunk_set_0:
    .cfi_adjust_cfa_offset 8
    leaq 8(%rsp), %rsp
    .cfi_adjust_cfa_offset -8
    ret
.LBB2:
    call .Lthunk_set_1
.Lthunk_spec_1:
    pause
    lfence
    jmp .Lthunk_spec_1
.Lthunk_set_1:
    .cfi_adjust_cfa_offset 8
    leaq 8(%rsp), %rsp
    .cfi_adjust_cfa_offset -8
    ret
.cfi_endproc
g:
    call .Lthunk_set_2
.Lthunk_spec_2:
    pause
    lfence
    jmp .Lthunk_spec_2
.Lthunk_set_2:
    leaq 8(%rsp), %rsp
    ret
"
        );
    }

    /// IA-32: a word of four, `%esp`, and the return that pops its hidden
    /// argument goes through `%ecx`.  Inline, the code behind that thunk is
    /// described from the frame in front of the `call` again.
    #[test]
    fn ia32_thunks_have_a_word_of_four_and_the_ecx_return() {
        let text =
            "f:\n    jmp __x86_return_thunk\ng:\n    popl %ecx\n    jmp __x86_return_thunk_ecx\n";
        let defined = thunks(text, DEFINE, true);
        assert!(defined.contains(
            "__x86_return_thunk:\n    call .Lthunk_set_0\n.Lthunk_spec_0:\n    pause\n    lfence\n\
             \x20   jmp .Lthunk_spec_0\n.Lthunk_set_0:\n    leal 4(%esp), %esp\n    ret\n"
        ));
        assert!(defined.contains(
            "__x86_return_thunk_ecx:\n    call .Lthunk_set_1\n.Lthunk_spec_1:\n    pause\n    lfence\n\
             \x20   jmp .Lthunk_spec_1\n.Lthunk_set_1:\n    movl %ecx, (%esp)\n    ret\n"
        ));
        let inline = thunks(
            ".cfi_startproc\n    popl %ecx\n    jmp __x86_return_thunk_ecx\n.LBB1:\n.cfi_endproc\n",
            Thunks {
                returns: ThunkPlace::Inline,
                ..Thunks::default()
            },
            true,
        );
        assert_eq!(
            inline,
            ".cfi_startproc\n    popl %ecx\n    call .Lthunk_set_0\n.Lthunk_spec_0:\n    pause\n\
             \x20   lfence\n    jmp .Lthunk_spec_0\n.Lthunk_set_0:\n    .cfi_adjust_cfa_offset 4\n\
             \x20   movl %ecx, (%esp)\n    ret\n    .cfi_adjust_cfa_offset -4\n.LBB1:\n.cfi_endproc\n"
        );
    }

    /// `-mindirect-branch-cs-prefix`: the thunks of `%r8`-`%r15` and no
    /// others, calls and jumps, once; the jump's trap stays behind it.
    #[test]
    fn the_cs_prefix_is_for_the_thunks_of_the_extended_registers() {
        let cs = Thunks {
            cs_prefix: true,
            ..Thunks::default()
        };
        let text = "    call __x86_indirect_thunk_r10\n    jmp __x86_indirect_thunk_r8\n\
                    \x20   call __x86_indirect_thunk_rax\n    jmp __x86_indirect_thunk_rdi\n\
                    \x20   cs call __x86_indirect_thunk_r15\n    call __x86_indirect_thunk_r16\n\
                    \x20   jmp __x86_return_thunk\n    call other\n";
        assert_eq!(
            thunks(text, cs, false),
            "    cs call __x86_indirect_thunk_r10\n    cs jmp __x86_indirect_thunk_r8\n\
             \x20   call __x86_indirect_thunk_rax\n    jmp __x86_indirect_thunk_rdi\n\
             \x20   cs call __x86_indirect_thunk_r15\n    call __x86_indirect_thunk_r16\n\
             \x20   jmp __x86_return_thunk\n    call other\n"
        );
        let trapped = apply(
            "    jmp __x86_indirect_thunk_r11\n    cs jmp __x86_indirect_thunk_r9\n".to_string(),
            LateText {
                sls: ALL,
                thunks: cs,
                ..LateText::default()
            },
        );
        assert_eq!(
            trapped,
            "    cs jmp __x86_indirect_thunk_r11\n    int3\n    cs jmp __x86_indirect_thunk_r9\n    int3\n"
        );
    }

    /// A thunk a person names in an `asm` statement is theirs to supply:
    /// nothing is defined for it, prefixed or expanded.
    #[test]
    fn a_thunk_named_in_an_asm_statement_is_the_programs() {
        let text = "f:\n#APP\n    call __x86_indirect_thunk_r10\n    jmp __x86_return_thunk\n\
                    \x20   call *%rax\n    jmp *(%rdi)\n    ret\n    ret $8\n#NO_APP\n    nop\n";
        let all = Thunks {
            indirect: ThunkPlace::Object,
            returns: ThunkPlace::Object,
            cs_prefix: true,
        };
        assert_eq!(thunks(text, all, false), text);
        let inline = Thunks {
            returns: ThunkPlace::Inline,
            ..Thunks::default()
        };
        assert_eq!(thunks(text, inline, false), text);
    }

    /// Names that only begin like a thunk's are not thunks.
    #[test]
    fn names_that_begin_alike_are_not_thunks() {
        let text = "    jmp __x86_return_thunker\n    call __x86_indirect_thunks\n    jmp __x86_return_thunk2\n";
        // `__x86_indirect_thunks` is not `__x86_indirect_thunk_...`, and the
        // return thunk's name ends there or goes on with `_REG`.
        let all = Thunks {
            indirect: ThunkPlace::Object,
            returns: ThunkPlace::Object,
            cs_prefix: true,
        };
        assert_eq!(thunks(text, all, false), text);
    }

    // ── the branches themselves ─────────────────────────────────────────────

    const EXTERN: Thunks = Thunks {
        indirect: ThunkPlace::Extern,
        returns: ThunkPlace::Extern,
        cs_prefix: false,
    };

    const INLINE: Thunks = Thunks {
        indirect: ThunkPlace::Inline,
        returns: ThunkPlace::Inline,
        cs_prefix: false,
    };

    /// No emitter has to remember the option: an indirect call or jump
    /// through a register that reaches the finished text goes through that
    /// register's thunk, on both machines, with every spelling of the
    /// mnemonic.
    #[test]
    fn a_branch_through_a_register_goes_through_its_thunk() {
        let text = "f:\n    call *%eax\n    calll *%esi\n    jmp *%ecx\n    notrack jmp *%edx\n";
        assert_eq!(
            thunks(text, EXTERN, true),
            "f:\n    call __x86_indirect_thunk_eax\n    call __x86_indirect_thunk_esi\n\
             \x20   jmp __x86_indirect_thunk_ecx\n    jmp __x86_indirect_thunk_edx\n"
        );
        let text = "f:\n    call *%r11\n    callq *%rax\n    jmpq *%rdx\n    jmp *%r9 # tail\n";
        assert_eq!(
            thunks(text, EXTERN, false),
            "f:\n    call __x86_indirect_thunk_r11\n    call __x86_indirect_thunk_rax\n\
             \x20   jmp __x86_indirect_thunk_rdx\n    jmp __x86_indirect_thunk_r9\n"
        );
        // The prefix and the trap are those of a thunk branch an emitter
        // wrote.
        let hardened = apply(
            text.to_string(),
            LateText {
                sls: ALL,
                thunks: Thunks {
                    cs_prefix: true,
                    ..EXTERN
                },
                ..LateText::default()
            },
        );
        assert_eq!(
            hardened,
            "f:\n    cs call __x86_indirect_thunk_r11\n    call __x86_indirect_thunk_rax\n\
             \x20   jmp __x86_indirect_thunk_rdx\n    int3\n    cs jmp __x86_indirect_thunk_r9\n    int3\n"
        );
        // `keep` for the branches keeps them, whatever the returns do.
        let only_returns = Thunks {
            indirect: ThunkPlace::Keep,
            ..EXTERN
        };
        assert_eq!(
            thunks("    call *%eax\n    jmp *%eax\n", only_returns, true),
            "    call *%eax\n    jmp *%eax\n"
        );
    }

    /// `thunk`: what the rule named is defined like what an emitter named,
    /// once each -- the thunk without a register too.
    #[test]
    fn the_thunks_of_rewritten_branches_are_defined() {
        let out = thunks(
            "f:\n    call *%eax\n    jmp *%eax\n    jmp *8(%ebp)\n    ret\n",
            DEFINE,
            true,
        );
        assert!(out.starts_with(
            "f:\n    call __x86_indirect_thunk_eax\n    jmp __x86_indirect_thunk_eax\n\
             \x20   pushl 8(%ebp)\n    jmp __x86_indirect_thunk\n    jmp __x86_return_thunk\n\
             .section .text.__x86_indirect_thunk,"
        ));
        for name in [
            "__x86_indirect_thunk",
            "__x86_indirect_thunk_eax",
            "__x86_return_thunk",
        ] {
            assert_eq!(out.matches(&format!("\n{name}:\n")).count(), 1, "{name}");
        }
        assert!(out.contains(
            "\n__x86_indirect_thunk:\n    call .Lthunk_set_0\n.Lthunk_spec_0:\n    pause\n    lfence\n\
             \x20   jmp .Lthunk_spec_0\n.Lthunk_set_0:\n    leal 4(%esp), %esp\n    ret\n"
        ));
        assert!(out.contains(".Lthunk_set_1:\n    movl %eax, (%esp)\n    ret\n"));
    }

    /// `thunk-inline`: a jump is the thunk's instructions; a call is a call
    /// of them, so that what the callee returns to is the line behind the
    /// site.  The unwind rule follows each push and is back where the code
    /// goes on.
    #[test]
    fn an_inline_thunk_for_a_register() {
        assert_eq!(
            thunks(
                "f:\n.cfi_startproc\n    call *%eax\n    jmp *%edx\n.cfi_endproc\n",
                INLINE,
                true
            ),
            "\
f:
.cfi_startproc
    jmp .Lthunk_out_0
.Lthunk_in_0:
    .cfi_adjust_cfa_offset 4
    call .Lthunk_set_1
.Lthunk_spec_1:
    pause
    lfence
    jmp .Lthunk_spec_1
.Lthunk_set_1:
    .cfi_adjust_cfa_offset 4
    movl %eax, (%esp)
    ret
    .cfi_adjust_cfa_offset -8
.Lthunk_out_0:
    call .Lthunk_in_0
    call .Lthunk_set_2
.Lthunk_spec_2:
    pause
    lfence
    jmp .Lthunk_spec_2
.Lthunk_set_2:
    .cfi_adjust_cfa_offset 4
    movl %edx, (%esp)
    ret
    .cfi_adjust_cfa_offset -4
.cfi_endproc
"
        );
    }

    /// A target in memory is pushed and reached through the thunk that
    /// returns to the word on top of the stack.  In a call the push stands
    /// behind the site's own `call`: an operand addressed from the stack
    /// pointer is a word further up, any other is what it was.
    #[test]
    fn a_branch_through_memory_pushes_its_target() {
        assert_eq!(
            thunks(
                "f:\n    jmp *.Ljt_0(,%eax,4)\n    call *12(%esp)\n    call *(%esp)\n    call *-8(%ebp)\n\
                 \x20   call *ext@GOT(%ebx)\n    call *(%esp,%eax,4)\n    call *table+8(%esp)\n",
                EXTERN,
                true
            ),
            "\
f:
    pushl .Ljt_0(,%eax,4)
    jmp __x86_indirect_thunk
    jmp .Lthunk_out_0
.Lthunk_in_0:
    pushl 16(%esp)
    jmp __x86_indirect_thunk
.Lthunk_out_0:
    call .Lthunk_in_0
    jmp .Lthunk_out_1
.Lthunk_in_1:
    pushl 4(%esp)
    jmp __x86_indirect_thunk
.Lthunk_out_1:
    call .Lthunk_in_1
    jmp .Lthunk_out_2
.Lthunk_in_2:
    pushl -8(%ebp)
    jmp __x86_indirect_thunk
.Lthunk_out_2:
    call .Lthunk_in_2
    jmp .Lthunk_out_3
.Lthunk_in_3:
    pushl ext@GOT(%ebx)
    jmp __x86_indirect_thunk
.Lthunk_out_3:
    call .Lthunk_in_3
    jmp .Lthunk_out_4
.Lthunk_in_4:
    pushl 4(%esp,%eax,4)
    jmp __x86_indirect_thunk
.Lthunk_out_4:
    call .Lthunk_in_4
    jmp .Lthunk_out_5
.Lthunk_in_5:
    pushl table+8+4(%esp)
    jmp __x86_indirect_thunk
.Lthunk_out_5:
    call .Lthunk_in_5
"
        );
        // x86-64, inline, with unwind information: two words are on the
        // stack at the thunk's `ret`, none where the code goes on.
        assert_eq!(
            thunks(
                ".cfi_startproc\n    call *fp(%rip)\n    jmpq *.Ljt_0(,%r11,8)\n.cfi_endproc\n",
                INLINE,
                false
            ),
            "\
.cfi_startproc
    jmp .Lthunk_out_0
.Lthunk_in_0:
    .cfi_adjust_cfa_offset 8
    pushq fp(%rip)
    .cfi_adjust_cfa_offset 8
    call .Lthunk_set_1
.Lthunk_spec_1:
    pause
    lfence
    jmp .Lthunk_spec_1
.Lthunk_set_1:
    .cfi_adjust_cfa_offset 8
    leaq 8(%rsp), %rsp
    .cfi_adjust_cfa_offset -8
    ret
    .cfi_adjust_cfa_offset -16
.Lthunk_out_0:
    call .Lthunk_in_0
    pushq .Ljt_0(,%r11,8)
    .cfi_adjust_cfa_offset 8
    call .Lthunk_set_2
.Lthunk_spec_2:
    pause
    lfence
    jmp .Lthunk_spec_2
.Lthunk_set_2:
    .cfi_adjust_cfa_offset 8
    leaq 8(%rsp), %rsp
    .cfi_adjust_cfa_offset -8
    ret
    .cfi_adjust_cfa_offset -8
.cfi_endproc
"
        );
    }

    /// The offset of the frame address follows the stack pointer only
    /// where the address is computed from it.
    #[test]
    fn a_frame_pointer_rule_is_not_adjusted() {
        let text = ".cfi_startproc\n    .cfi_def_cfa_offset 16\n    .cfi_def_cfa_register %rbp\n\
                    \x20   jmp *(%rdi)\n    .cfi_remember_state\n    .cfi_def_cfa %rsp, 8\n\
                    \x20   jmp *(%rdi)\n    .cfi_restore_state\n    jmp *(%rdi)\n\
                    \x20   .cfi_def_cfa 7, 8\n    jmp *(%rdi)\n    .cfi_escape 0x0f, 0x03, 0x76, 0x78, 0x06\n\
                    \x20   jmp *(%rdi)\n.cfi_endproc\n    jmp *(%rdi)\n";
        let out = thunks(text, EXTERN, false);
        let adjusted: Vec<bool> = out
            .split("    pushq (%rdi)\n")
            .skip(1)
            .map(|rest| rest.starts_with("    .cfi_adjust_cfa_offset 8\n"))
            .collect();
        assert_eq!(adjusted, [false, true, false, true, false, false], "{out}");
        // IA-32 numbers its stack pointer 4.
        let ia32 = thunks(
            ".cfi_startproc\n    .cfi_def_cfa 5, 8\n    jmp *(%edi)\n    .cfi_def_cfa 4, 4\n    jmp *(%edi)\n",
            EXTERN,
            true,
        );
        assert_eq!(
            ia32.matches(".cfi_adjust_cfa_offset 4\n").count(),
            1,
            "{ia32}"
        );
    }

    /// What is not an indirect branch of the program: a call that is part
    /// of a TLS sequence the linker rewrites, and everything in an `asm`
    /// statement.
    #[test]
    fn the_linkers_calls_stay_what_they_are() {
        let text = "    call *tls_cell@TLSCALL(%rax)\n    call *__tls_get_addr@GOTPCREL(%rip)\n\
                    \x20   call *___tls_get_addr@GOT(%ebx)\n#APP\n    call *%rax\n    jmp *%rax\n#NO_APP\n";
        for place in [EXTERN, DEFINE, INLINE] {
            assert_eq!(thunks(text, place, false), text);
        }
    }

    /// Every return goes through the return thunk, whoever wrote it: the
    /// helpers the code generators emit as text have a `ret` of their own.
    /// Two do not: `__x86.get_pc_thunk.REG` returns the address it was
    /// called for, and the `ret` behind a store over the top of the stack
    /// is an inline thunk's own.
    #[test]
    fn a_return_goes_through_the_return_thunk() {
        let text = "helper:\n    ret\n.Llocal:\n    retl\n__x86.get_pc_thunk.bx:\n    movl (%esp), %ebx\n\
                    \x20   ret\n.Linside:\n    ret\nnext:\n    movl %eax, (%esp)\n    ret\n\
                    \x20   movl (%esp), %eax\n    ret\n";
        assert_eq!(
            thunks(text, EXTERN, true),
            "helper:\n    jmp __x86_return_thunk\n.Llocal:\n    jmp __x86_return_thunk\n\
             __x86.get_pc_thunk.bx:\n    movl (%esp), %ebx\n    ret\n.Linside:\n    ret\n\
             next:\n    movl %eax, (%esp)\n    ret\n    movl (%esp), %eax\n    jmp __x86_return_thunk\n"
        );
        // A label between the store and the `ret` is another way to the
        // `ret`: it is a return then.
        assert_eq!(
            thunks("    movq %rax, (%rsp)\n.L1:\n    ret\n", EXTERN, false),
            "    movq %rax, (%rsp)\n.L1:\n    jmp __x86_return_thunk\n"
        );
        // `keep` for the returns keeps them.
        let only_branches = Thunks {
            returns: ThunkPlace::Keep,
            ..EXTERN
        };
        assert_eq!(thunks("    ret\n", only_branches, false), "    ret\n");
        // GCC 16.2 puts no trap behind the jump to the return thunk.
        let trapped = apply(
            "    ret\n".to_string(),
            LateText {
                sls: ALL,
                thunks: EXTERN,
                ..LateText::default()
            },
        );
        assert_eq!(trapped, "    jmp __x86_return_thunk\n");
    }

    /// The popping return of a function that leaves `%ecx` free is GCC's:
    /// the return address goes to the thunk in `%ecx`, and the unwind rule
    /// says so for the two instructions it is true of.  GCC 16.2, `-m32
    /// -O2 -mfunction-return=thunk-extern`, a function returning a
    /// structure: `popl %ecx / .cfi_register 8, 1 / .cfi_def_cfa_offset 0 /
    /// leal 4(%esp), %esp / .cfi_def_cfa_offset -4 / jmp
    /// __x86_return_thunk_ecx`.
    #[test]
    fn a_popping_return_of_the_code_generator_goes_through_ecx() {
        let frees: FxHashSet<String> = ["make".to_string()].into_iter().collect();
        let run = |text: &str, thunks: Thunks| {
            super::apply(
                text.to_string(),
                LateText {
                    thunks,
                    ia32: true,
                    ..LateText::default()
                },
                &frees,
            )
        };
        let text = "make:\n.cfi_startproc\n    movl %esi, %eax\n    ret $4\n.LBB1:\n    ret $4\n.cfi_endproc\n";
        assert_eq!(
            run(text, EXTERN),
            "\
make:
.cfi_startproc
    movl %esi, %eax
    popl %ecx
    .cfi_register 8, 1
    .cfi_adjust_cfa_offset -4
    leal 4(%esp), %esp
    .cfi_adjust_cfa_offset -4
    jmp __x86_return_thunk_ecx
    .cfi_adjust_cfa_offset 8
    .cfi_restore 8
.LBB1:
    popl %ecx
    .cfi_register 8, 1
    .cfi_adjust_cfa_offset -4
    leal 4(%esp), %esp
    .cfi_adjust_cfa_offset -4
    jmp __x86_return_thunk_ecx
    .cfi_adjust_cfa_offset 8
    .cfi_restore 8
.cfi_endproc
"
        );
        // The object defines the thunk it names; inline, the thunk's
        // instructions stand at the return and store `%ecx` over the word
        // their own `call` pushed.
        let defined = run(text, DEFINE);
        assert!(
            defined.contains("    jmp __x86_return_thunk_ecx\n"),
            "{defined}"
        );
        assert!(
            defined.contains("\n__x86_return_thunk_ecx:\n.cfi_startproc\n    call .Lthunk_set_0\n"),
            "{defined}"
        );
        assert!(!defined.contains("\n__x86_return_thunk:\n"), "{defined}");
        assert_eq!(
            run(
                "make:\n.cfi_startproc\n    ret $12\n.LBB1:\n.cfi_endproc\n",
                INLINE
            ),
            "\
make:
.cfi_startproc
    popl %ecx
    .cfi_register 8, 1
    .cfi_adjust_cfa_offset -4
    leal 12(%esp), %esp
    .cfi_adjust_cfa_offset -12
    call .Lthunk_set_0
.Lthunk_spec_0:
    pause
    lfence
    jmp .Lthunk_spec_0
.Lthunk_set_0:
    .cfi_adjust_cfa_offset 4
    movl %ecx, (%esp)
    ret
    .cfi_adjust_cfa_offset 12
    .cfi_restore 8
.LBB1:
.cfi_endproc
"
        );
        // Without unwind information there is no rule to keep.
        assert_eq!(
            run("make:\n    ret $4\n", EXTERN),
            "make:\n    popl %ecx\n    leal 4(%esp), %esp\n    jmp __x86_return_thunk_ecx\n"
        );
        // A return that pops nothing has its address where the thunk of an
        // ordinary return looks for it.
        assert_eq!(
            run("make:\n    ret\n", EXTERN),
            "make:\n    jmp __x86_return_thunk\n"
        );
        // The name is the function's: another function, and whatever stands
        // behind a label somebody put inside this one, keeps every register.
        for text in [
            "other:\n    ret $4\n",
            "make:\n    nop\ninside:\n    ret $4\n",
            "    ret $4\n",
        ] {
            let out = run(text, EXTERN);
            assert!(out.contains("    pushl %eax\n"), "{text}: {out}");
            assert!(!out.contains("%ecx"), "{text}: {out}");
            assert!(
                out.ends_with("    jmp __x86_return_thunk\n"),
                "{text}: {out}"
            );
        }
        // A local label is inside the function.
        let out = run("make:\n    nop\n.LBB7:\n1:\n    ret $4\n", EXTERN);
        assert!(out.contains("    popl %ecx\n"), "{out}");
        // x86-64 has no return that pops: the name alone decides nothing.
        let out = super::apply(
            "make:\n    ret $8\n".to_string(),
            LateText {
                thunks: EXTERN,
                ia32: false,
                ..LateText::default()
            },
            &frees,
        );
        assert!(
            out.contains("    pushq %rax\n") && !out.contains("%ecx"),
            "{out}"
        );
    }

    /// Any other return that pops arguments moves its return address over
    /// the last word of them first, through no register that could carry
    /// part of the value, and the unwind rule follows.
    #[test]
    fn a_popping_return_keeps_every_register() {
        assert_eq!(
            thunks(".cfi_startproc\n    ret $12\n.LBB1:\n", EXTERN, true),
            "\
.cfi_startproc
    pushl %eax
    .cfi_adjust_cfa_offset 4
    movl 4(%esp), %eax
    movl %eax, 16(%esp)
    popl %eax
    .cfi_adjust_cfa_offset -4
    leal 12(%esp), %esp
    .cfi_adjust_cfa_offset -12
    jmp __x86_return_thunk
    .cfi_adjust_cfa_offset 12
.LBB1:
"
        );
        let inline = thunks("    ret $4\n", INLINE, true);
        assert!(
            inline.starts_with(
                "    pushl %eax\n    movl 4(%esp), %eax\n    movl %eax, 8(%esp)\n    popl %eax\n\
                 \x20   leal 4(%esp), %esp\n    call .Lthunk_set_0\n"
            ),
            "{inline}"
        );
        assert!(inline.ends_with(".Lthunk_set_0:\n    leal 4(%esp), %esp\n    ret\n"));
        // A count that is no number is left alone.
        assert_eq!(thunks("    ret $COUNT\n", EXTERN, true), "    ret $COUNT\n");
    }

    #[test]
    fn the_values_of_a_thunk_option() {
        for place in [
            ThunkPlace::Keep,
            ThunkPlace::Extern,
            ThunkPlace::Object,
            ThunkPlace::Inline,
        ] {
            assert_eq!(
                place.written_here(),
                matches!(place.value(), "thunk" | "thunk-inline")
            );
        }
        assert_eq!(ThunkPlace::default().value(), "keep");
    }
}
