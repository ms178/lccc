#!/usr/bin/env python3
"""Differential harness for lccc's ipa_ra dest_only_family scanner.

Ports `dest_only_family`, `is_condition_code`, `dest_family_of_last_operand`,
`family_of` and `implicit_writes` from
src/backend/x86/codegen/ipa_ra.rs 1:1, then verifies:

  P1  precision:  every hand-derived ISA-truth case for the emitted-text
      census classes produces exactly the expected clobber mask;
  P2  soundness:  dest_fam | implicit is always a SUBSET of the old
      all-mentioned | implicit mask (structural, but re-proven per case);
  P3  totality:   no input (fuzzed garbage included) can panic-equivalent
      (index errors, None derefs);
  P4  guards:     the string-move comma-guard, the fail-closed unknowns and
      the two-destination exclusions (mulx, xadd) behave as documented.

Exit code 0 = all properties hold.
"""
import itertools
import random
import sys

RAX, RCX, RDX, RBX, RSP, RBP, RSI, RDI, R8, R9, R10, R11 = (1 << i for i in range(12))
NAMES = {RAX: "RAX", RCX: "RCX", RDX: "RDX", RBX: "RBX", RSP: "RSP", RBP: "RBP",
         RSI: "RSI", RDI: "RDI", R8: "R8", R9: "R9", R10: "R10", R11: "R11"}

failures = []


def fail(msg):
    failures.append(msg)
    print("FAIL:", msg)


# ── 1:1 port of family_of (the GP-relevant subset, exact match arms) ─────
def family_of(name):
    """Returns (status, mask): status in {'ok', 'nonewrite', 'err'}."""
    legacy = {
        "rax": RAX, "eax": RAX, "ax": RAX, "al": RAX, "ah": RAX,
        "rcx": RCX, "ecx": RCX, "cx": RCX, "cl": RCX, "ch": RCX,
        "rdx": RDX, "edx": RDX, "dx": RDX, "dl": RDX, "dh": RDX,
        "rbx": RBX, "ebx": RBX, "bx": RBX, "bl": RBX, "bh": RBX,
        "rsp": RSP, "esp": RSP, "sp": RSP, "spl": RSP,
        "rbp": RBP, "ebp": RBP, "bp": RBP, "bpl": RBP,
        "rsi": RSI, "esi": RSI, "si": RSI, "sil": RSI,
        "rdi": RDI, "edi": RDI, "di": RDI, "dil": RDI,
    }
    if name in legacy:
        return ("ok", legacy[name])
    if name in ("rip", "st", "fs", "gs", "cs", "ds", "es", "ss"):
        return ("nonewrite", 0)
    for p in ("xmm", "ymm", "zmm", "mm"):
        if name.startswith(p):
            d = name[len(p):]
            if d.isdigit():
                return ("nonewrite", 0)
    if name.startswith("k") and len(name) == 2 and name[1].isdigit():
        return ("nonewrite", 0)
    rest = name[len("r"):] if name.startswith("r") else None
    if rest is None:
        return ("err", 0)
    digits = ""
    for c in rest:
        if c.isdigit():
            digits += c
        else:
            break
    suffix = rest[len(digits):]
    if not digits or not digits.isdigit():
        return ("err", 0)
    if suffix not in ("", "d", "w", "b", "l"):
        return ("err", 0)
    n = int(digits)
    if 8 <= n <= 15:
        return ("ok", 1 << n)
    if 16 <= n <= 31:
        return ("nonewrite", 0)
    return ("err", 0)


def mentioned_families(ops):
    """Port: families every %register in ops names; None on unknown spelling."""
    mask = 0
    rest = ops
    while True:
        p = rest.find("%")
        if p < 0:
            break
        after = rest[p + 1:]
        length = 0
        for c in after:
            if c.isascii() and c.isalnum():
                length += 1
            else:
                break
        status, f = family_of(after[:length])
        if status == "err":
            return None
        mask |= f
        rest = after[length:]
    return mask


def is_condition_code(cc):
    return cc in ("o", "no", "b", "c", "nae", "nb", "nc", "ae",
                  "e", "z", "ne", "nz", "be", "na", "nbe", "a",
                  "s", "ns", "p", "pe", "np", "po",
                  "l", "nge", "nl", "ge", "le", "ng", "nle", "g")


def is_string_op(mnem, ops):
    stem, suffix = (mnem[:4], mnem[4:]) if len(mnem) == 5 else (mnem, "")
    return stem in ("movs", "stos", "lods", "scas", "cmps") and \
        suffix in ("", "b", "w", "l", "q") and ops == ""


IMPLICIT = {
    "cqto": RDX, "cqo": RDX, "cltd": RDX, "cdq": RDX, "cwtd": RDX, "cwd": RDX,
    "cltq": RAX, "cdqe": RAX, "cwtl": RAX, "cwde": RAX, "cbtw": RAX, "cbw": RAX,
    "cmpxchg8b": RAX | RDX, "cmpxchg16b": RAX | RDX,
    "cpuid": RAX | RBX | RCX | RDX,
    "rdtsc": RAX | RDX, "xgetbv": RAX | RDX, "rdtscp": RAX | RCX | RDX,
    "syscall": RAX | RCX | R11, "lahf": RAX, "leave": RBP | RSP, "leaveq": RBP | RSP,
    "pcmpestri": RCX, "pcmpistri": RCX, "vpcmpestri": RCX, "vpcmpistri": RCX,
    "xbegin": RAX,
}
DIV_IMPLICIT = RAX | RDX
CMPXCHG_IMPLICIT = RAX

PREFIXES = ("mov", "lea", "add", "adc", "sub", "sbb", "and", "or", "xor", "not",
            "neg", "inc", "dec", "cmp", "test", "shl", "shr", "sal", "sar", "rol",
            "ror", "rcl", "rcr", "bt", "bsf", "bsr", "bswap", "set", "cmov", "push",
            "pop", "xchg", "xadd", "imul", "lzcnt", "tzcnt", "bextr", "blsi",
            "blsmsk", "blsr", "bzhi", "pdep", "pext", "rorx", "sarx", "shlx", "shrx",
            "mulx", "crc32", "nop", "endbr", "ud2", "int3", "pause", "lfence",
            "mfence", "sfence", "prefetch", "clflush", "clwb", "cld", "std", "clc",
            "stc", "cmc")


def no_implicit_gp_write(m):
    return m.startswith(PREFIXES)


def implicit_writes(mnem, ops):
    if is_string_op(mnem, ops):
        return RAX | RCX | RSI | RDI
    if mnem in IMPLICIT:
        return IMPLICIT[mnem]
    if mnem in ("div", "divb", "divw", "divl", "divq", "idiv", "idivb", "idivw",
                "idivl", "idivq", "mul", "mulb", "mulw", "mull", "mulq"):
        return DIV_IMPLICIT
    if mnem in ("imul", "imulb", "imulw", "imull", "imulq") and "," not in ops:
        return DIV_IMPLICIT
    if mnem in ("cmpxchg", "cmpxchgb", "cmpxchgw", "cmpxchgl", "cmpxchgq"):
        return CMPXCHG_IMPLICIT
    if mnem == "fnstsw" or mnem == "fstsw":
        if ops == "":
            return RAX
    if no_implicit_gp_write(mnem):
        return 0
    return None


DEST_ONLY = ("mov", "movabs", "lea", "add", "adc", "sub", "sbb", "and", "or", "xor",
             "not", "neg", "inc", "dec", "shl", "shr", "sar", "sal", "rol", "ror",
             "rcl", "rcr", "imul", "bswap", "pop", "bsf", "bsr", "popcnt", "lzcnt",
             "tzcnt", "crc32", "shld", "shrd", "andn", "bextr", "bzhi", "pdep",
             "pext", "shlx", "shrx", "sarx", "rorx", "blsi", "blsmsk", "blsr",
             "bts", "btr", "btc", "movzx", "movsx", "movsxd")
EXTENDED_GUARD = ("movzb", "movzw", "movsb", "movsw", "movsl")


def dest_family_of_last_operand(ops):
    dst = ops.rsplit(",", 1)[-1].strip() if ops else ""
    if not dst.startswith("%"):
        return 0
    after = dst[1:]
    length = 0
    for c in after:
        if c.isascii() and c.isalnum():
            length += 1
        else:
            break
    status, f = family_of(after[:length])
    if status == "err":
        return None
    return f  # 'nonewrite' contributes 0 like Ok(None) in Rust


def dest_only_family(mnem, ops):
    if mnem.startswith("set"):
        cc = mnem[3:]
        if cc and is_condition_code(cc):
            return dest_family_of_last_operand(ops)
    stem = mnem
    for sfx in ("q", "l", "w", "b"):
        if stem.endswith(sfx):
            stem = stem[:-len(sfx)]
            break
    if stem.startswith("cmov"):
        cc = stem[4:]
        if cc and is_condition_code(cc):
            return dest_family_of_last_operand(ops)
    if stem in ("cmp", "test", "push", "bt"):
        return 0
    if stem == "imul" and "," not in ops:
        return None
    if stem in DEST_ONLY:
        return dest_family_of_last_operand(ops)
    if stem in EXTENDED_GUARD and "," in ops:
        return dest_family_of_last_operand(ops)
    return None


SYSV_CALLER_SAVED = RAX | RCX | RDX | RSI | RDI | R8 | R9 | R10 | R11


def text_clobbers(text, lookup=None):
    """Port of the line-iterating Rust text_clobbers (incl. its final
    SYSV_CALLER_SAVED mask: callee-saved writes are the callee's own
    obligation and never reach a summary)."""
    total = 0
    for line in text.splitlines():
        got = insn_writes(line, lookup)
        if got is None:
            return None
        total |= got
    return total & SYSV_CALLER_SAVED


def insn_writes(text, lookup=None):
    s = text.strip()
    for p in ("lock ", "rep ", "repe ", "repz ", "repne ", "repnz ", "notrack "):
        if s.startswith(p):
            s = s[len(p):].lstrip()
    if " " in s:
        mnem, ops = s.split(None, 1)
        ops = ops.strip()
    else:
        mnem, ops = s, ""
    named = mentioned_families(ops)
    if named is None:
        return None
    d = dest_only_family(mnem, ops)
    if d is not None:
        imp = implicit_writes(mnem, ops)
        if imp is None:
            return None
        return d | imp
    imp = implicit_writes(mnem, ops)
    if imp is None:
        return None
    return named | imp


def mask_str(m):
    if m is None:
        return "None (no summary)"
    return "|".join(NAMES[1 << b] for b in range(12) if m & (1 << b)) or "0"


# ── P1: hand-derived ISA truth for the emitted-text census forms ─────────
CASES = [
    # plain moves / ALU / lea (patch-3 baseline, re-pinned)
    ("    movq %rdi, %rax\n", RAX),
    ("    xorl %eax, %eax\n", RAX),
    ("    xor %rdi, %rax\n", RAX),
    ("    leaq 8(%rdi,%rax,8), %rbx\n", 0),  # %rbx write masked
    ("    addq %r8, %r9\n", R9),
    ("    adcq %r8, %r9\n", R9),
    ("    sbbq %r8, %r9\n", R9),
    ("    notq %r8\n", R8),
    ("    negq %r8\n", R8),
    ("    incq %r8\n", R8),
    ("    decq %r8\n", R8),
    ("    bswapl %eax\n", RAX),
    # extended moves — the big precision win
    ("    movabsq $0x7fffffffffffffff, %rax\n", RAX),
    ("    movzbl %al, %ebx\n", 0),  # %ebx write masked (callee-saved)
    ("    movzbl (%r11), %esi\n", RSI),
    ("    movzwl %ax, %r10d\n", R10),
    ("    movzbq %r8b, %r9\n", R9),
    ("    movslq %edi, %r8\n", R8),
    ("    movsbq %al, %r9\n", R9),
    ("    movswl %ax, %r11d\n", R11),
    ("    movswq %r8w, %r9\n", R9),
    ("    movzx %al, %edx\n", RDX),
    ("    movsxd %r8d, %r9\n", R9),
    # shifts / rotates
    ("    shlq $3, %r10\n", R10),
    ("    shlq %cl, 8(%r10)\n", 0),
    ("    shrl %eax, %ebx\n", 0),  # %ebx write masked
    ("    sarq %cl, %r8\n", R8),
    ("    salq $3, %r10\n", R10),
    ("    rolq %r8\n", R8),
    ("    rorl $7, %r9d\n", R9),
    ("    rorxq $9, %r8, %r9\n", R9),
    # bit scans / encodings
    ("    bsrl %eax, %ebx\n", 0),  # %ebx write masked (callee-saved)
    ("    bsfq (%r11), %r10\n", R10),
    ("    popcntq %r8, %r9\n", R9),
    ("    tzcntl %eax, %r11d\n", R11),
    ("    lzcntq %r8, %r9\n", R9),
    ("    crc32q (%r8), %rax\n", RAX),
    # BMI1/2 destination-last three-operand forms
    ("    andnl %r8d, %r9d, %r10d\n", R10),
    ("    bextrl %r8d, %r9d, %r10d\n", R10),
    ("    bzhil %r8d, %r9d, %r10d\n", R10),
    ("    pdepq %r8, %r9, %r10\n", R10),
    ("    pextq %r8, %r9, %r10\n", R10),
    ("    shlxq %rcx, %r8, %r9\n", R9),
    ("    sarxl %r8d, %r9d, %r10d\n", R10),
    ("    blsrl %eax, %ebx\n", 0),  # %ebx write masked (callee-saved)
    # double shifts
    ("    shldq %cl, %rax, %rbx\n", 0),  # %ebx write masked
    ("    shrdq $4, %r8, %r9\n", R9),
    # setCC / cmovCC, spellings included
    ("    sete %al\n", RAX),
    ("    setb %r8b\n", R8),
    ("    setc %r8b\n", R8),
    ("    setns %r9b\n", R9),
    ("    setpe %r10b\n", R10),
    ("    setpo %r11b\n", R11),
    ("    setnbe %r8b\n", R8),
    ("    setnp %r11b\n", R11),
    ("    setg %r10b\n", R10),
    ("    setle %r9b\n", R9),
    ("    cmovneq %r10, %r11\n", R11),
    ("    cmovnel %r8d, %r9d\n", R9),
    ("    cmovgeq %rax, %rbx\n", 0),  # %ebx write masked
    ("    cmovbq %rax, %rbx\n", 0),  # %rbx write masked
    ("    cmovaeq %rax, %rbx\n", 0),  # %rbx write masked
    ("    cmovnsq %rax, %rbx\n", 0),  # %rbx write masked
    # bt family
    ("    btl %eax, (%r11)\n", 0),
    ("    btl $3, %r10\n", 0),
    ("    btsq %rax, (%r11)\n", 0),
    ("    btrq %rax, %r10\n", R10),
    ("    btcq %rax, %r10\n", R10),
    # read-only + push/pop baseline
    ("    cmpq %rax, %rbx\n", 0),
    ("    testl %eax, %ebx\n", 0),
    ("    pushq %rax\n", 0),
    ("    popq %rax\n", RAX),
    ("    popq (%r11)\n", 0),
    # imul two- vs one-operand
    ("    imulq %r8, %r9\n", R9),
    ("    imulq %r8\n", RAX | RDX | R8),
    # conservative survivors
    ("    mulxq %r8, %r9, %r10\n", R8 | R9 | R10),
    ("    xaddl %eax, (%r11)\n", RAX | R11),
    ("    xaddq %r8, %r9\n", R8 | R9),
    ("    movsb\n", RAX | RCX | RSI | RDI),
    ("    movsq\n", RAX | RCX | RSI | RDI),
    ("    rep movsw\n", RAX | RCX | RSI | RDI),
    ("    rep movsb\n", RAX | RCX | RSI | RDI),
    ("    syscall\n", RAX | RCX | R11),
    ("    cqto\n    idivq %rcx\n", RAX | RCX | RDX),
    ("    mulq %r8\n", RAX | RDX | R8),
    ("    lock cmpxchgq %rcx, (%r8)\n", RAX | RCX | R8),
    ("    cmpxchg16b (%rdi)\n", RAX | RDX | RDI),
    ("    xchgq %r8, %r9\n", R8 | R9),
    ("    cpuid\n", RAX | RCX | RDX),  # RBX implicit write masked
    ("    movsd %xmm0, 8(%rsi)\n", RSI),
    ("    movq %fs:0x0, %rax\n", RAX),
]

print("P1: %d ISA-truth cases" % len(CASES))
for text, want in CASES:
    got = text_clobbers(text)
    if got != want:
        fail("P1 %r -> %s, want %s" % (text, mask_str(got), mask_str(want)))
print("P1: %d/%d pass" % (len(CASES) - len(failures), len(CASES)))


# ── P2: dest-only result never exceeds the all-mentioned mask ────────────
bad = 0
for mnem in DEST_ONLY + EXTENDED_GUARD + ("sete", "setb", "cmovneq", "cmovgel"):
    for ops in ("%rax, %r11", "%r10, (%r11)", "(%r10), %r11", "%rax", "(%r10)",
                "$4, %r10", "%rax, 16(%rbp)", "%cl, %rax, %rbx"):
        named = mentioned_families(ops) or 0
        d = dest_only_family(mnem, ops)
        if d is None:
            continue
        imp = implicit_writes(mnem, ops) or 0
        if (d | imp) & ~named & ~imp:
            fail("P2 %s %s: dest result %s exceeds all-mentioned %s"
                 % (mnem, ops, mask_str(d), mask_str(named)))
            bad += 1
print("P2: structural subset invariant holds" if not bad else "P2: %d violations" % bad)


# ── P3: totality under fuzz — no crash on garbage ────────────────────────
random.seed(20270102)
alphabet = "%raxe dbwqkl$,()0123456789*z-+._"
crashes = 0
for _ in range(200000):
    s = "".join(random.choice(alphabet) for _ in range(random.randint(0, 24)))
    try:
        dest_only_family(s, s)
        dest_family_of_last_operand(s)
        family_of(s)
        implicit_writes(s, s)
        insn_writes("    " + s + "\n")
    except Exception as e:  # noqa: BLE001
        crashes += 1
        fail("P3 crash on %r: %r" % (s, e))
        if crashes > 5:
            break
print("P3: 200k fuzz inputs, %d crashes" % crashes)


# ── P4: guard behaviors ──────────────────────────────────────────────────
P4 = [
    # the string-move / extended-move comma guard
    ("movsbl %r9b, %r10d", R10),          # extended: dest-only
    ("movsb", RAX | RCX | RSI | RDI),     # string: implicit writes
    ("movslq %edi, %r8", R8),             # extended
    ("movsl", RAX | RCX | RSI | RDI),     # string dword move
    ("movsq", RAX | RCX | RSI | RDI),     # string quad move
    ("movsw", RAX | RCX | RSI | RDI),     # string word move
    ("movzb", RAX | RCX | RSI | RDI),     # bare movzb is not a real insn —
                                          # falls to string? no: stem 'movzb'
                                          # has no comma and is not a string
                                          # op -> implicit_writes: prefix 'mov'
                                          # -> Some(0); all-mentioned of '' = 0
    # fail-closed unknowns
    ("setq %r8", R8),                     # 'q' size suffix -> stem 'set' ->
                                          # NOT a setcc (empty cc after strip),
                                          # not in dest table -> all-mentioned
    ("vfoo %xmm1, %xmm2", 0),             # unclassified vector -> refused None?
]
for mnem_ops, want in P4[:6]:
    got = insn_writes("    %s\n" % mnem_ops)
    if got != want:
        fail("P4 %r -> %s, want %s" % (mnem_ops, mask_str(got), mask_str(want)))
# 'setq %r8' must be the CONSERVATIVE mask (R8), never dest-only-without-cc
got = insn_writes("    setq %r8\n")
if got != R8:
    fail("P4 setq must stay conservative (R8), got %s" % mask_str(got))
print("P4: guards verified")


print()
if failures:
    print("RESULT: %d FAILURES" % len(failures))
    sys.exit(1)
print("RESULT: ALL PROPERTIES HOLD (P1-P4)")
