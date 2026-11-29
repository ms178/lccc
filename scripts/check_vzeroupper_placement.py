#!/usr/bin/env python3
"""Read the assembly lccc writes and hold what `vzeroupper` placement promises.

The placement (src/backend/x86_vzeroupper.rs) is a dataflow over the text of
each function.  This is a second reader of the same text, written apart from
it and tracking more than it does -- every one of `%ymm0..15` by itself -- so
that the two can disagree.  For every function whose prologue carries
`# LCCC_UPPER <in> <ret>` it holds, on every path:

value   No instruction reads bits above 127 of a register whose value a
        `vzeroupper` zeroed: a register written at 256 or 512 bits (or
        handed in, or handed back by a call) and not written again since.
        A read is a 256/512-bit source operand, a wide argument of a call or
        of a sibling call, and a return in a function that returns wide.

clean   Every ordinary call and every sibling call that passes no wide
        argument is entered with the upper halves clean, and no return
        without a wide result leaves a state the function made itself.

It prints what it counted, so that a run in which nothing was looked at is
visible, and it has a control for each check, run on the same text: with
`--control missing` every `vzeroupper` is taken out first, and sites MUST be
found dirty; with `--control planted` one is put in front of the first store
of a wide register in each function, and reads of a zeroed register MUST be
found.  A reader that finds neither would not have seen the defects it is
there for.

Inputs are C files, compiled with `--lccc` and the flags after `--`, or `.s`
files, read as they are.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tempfile
from pathlib import Path

CLEAN, INHERITED, OWN = 1, 2, 4
DIRTY = INHERITED | OWN

PREFIXES = {
    "bnd", "notrack", "lock", "rep", "repe", "repz", "repne", "repnz",
    "cs", "ds", "es", "fs", "gs", "ss", "data16", "data32", "addr32", "rex", "rex64",
}
# Mnemonics whose destination register is a source as well.
READS_DESTINATION = re.compile(r"^(vfn?m(add|sub)|vptest|vtestp|vp?gather|vp?scatter|vpdpb|vpdpw|vpmadd52|vpternlog|vpermi2|vpermt2)")
WIDE = re.compile(r"%([yz])mm(\d+)")
FUNCTION_LABEL = re.compile(r"^([A-Za-z_$][\w.$@]*):\s*$")
LABEL = re.compile(r"^(\S+):\s*$")


def split_operands(text: str) -> list[str]:
    out, depth, start = [], 0, 0
    for i, ch in enumerate(text):
        if ch in "({":
            depth += 1
        elif ch in ")}":
            depth -= 1
        elif ch == "," and depth == 0:
            out.append(text[start:i].strip())
            start = i + 1
    last = text[start:].strip()
    if last:
        out.append(last)
    return out


def mnemonic_of(code: str) -> tuple[str, str]:
    words = code.split(None, 1)
    while words and words[0] in PREFIXES:
        words = words[1].split(None, 1) if len(words) > 1 else []
    if not words:
        return "", ""
    return words[0], (words[1].strip() if len(words) > 1 else "")


def wide_registers(operand: str) -> list[int]:
    """The registers 0..15 an operand names at 256 or 512 bits."""
    return [int(n) for _, n in WIDE.findall(operand) if int(n) < 16]


class Line:
    """One line of a function, as this reader understands it."""

    __slots__ = ("text", "kind", "reads", "writes", "narrow_writes", "target", "wide_args",
                 "wide_ret", "fp_args", "number")

    def __init__(self, text: str, number: int):
        self.text = text
        self.number = number
        self.kind = "none"
        self.reads: list[int] = []
        self.writes: list[int] = []
        self.narrow_writes: list[int] = []
        self.target: str | None = None
        self.wide_args = False
        self.wide_ret = False
        self.fp_args = 8


def block_behind(lines: list[str], at: int) -> dict:
    """The marker block behind line `at`: one `# LCCC_CALL_ARGS`, no more."""
    found = {"ordinary": False, "tail": False, "wide_args": False, "wide_ret": False, "fp": 8}
    args_seen = upper_seen = False
    for text in lines[at + 1:]:
        text = text.strip()
        if not text.startswith("# LCCC_") or text.startswith("# LCCC_VOLATILE"):
            break
        words = text.split()
        name, rest = words[1], words[2:]
        if name == "LCCC_CALL_ARGS":
            if args_seen:
                break
            args_seen = True
            found["ordinary"] = True
        elif name == "LCCC_CALL_FP" and rest and rest[0].isdigit():
            found["fp"] = int(rest[0])
        elif name == "LCCC_CALL_UPPER":
            if not upper_seen:
                upper_seen = True
                found["ordinary"] = True
                legible = len(rest) == 2 and all(w.isdigit() for w in rest)
                found["wide_args"] = int(rest[0]) != 0 if legible else True
                found["wide_ret"] = int(rest[1]) != 0 if legible else True
        elif name == "LCCC_TAIL_CALL":
            found["tail"] = True
        elif name == "LCCC_TAIL_UPPER":
            found["tail"] = True
            if not upper_seen:
                upper_seen = True
                legible = len(rest) == 1 and rest[0].isdigit()
                found["wide_args"] = int(rest[0]) != 0 if legible else True
    return found


class Function:
    def __init__(self, name: str, lines: list[str], first_line: int):
        self.name = name
        self.raw = lines
        self.first_line = first_line
        self.marker: tuple[bool, bool] | None = None
        self.labels: dict[str, int] = {}
        self.lines: list[Line] = []
        for i, text in enumerate(lines):
            match = LABEL.match(text.strip())
            if match and " " not in text.strip():
                self.labels.setdefault(match.group(1), i)
        in_asm = False
        for i, text in enumerate(lines):
            line = Line(text, first_line + i)
            self.lines.append(line)
            stripped = text.strip()
            if stripped.startswith("# LCCC_UPPER"):
                words = stripped.split()[2:]
                if len(words) == 2 and all(w.isdigit() for w in words):
                    self.marker = (int(words[0]) != 0, int(words[1]) != 0)
            if stripped == "#APP":
                in_asm = True
                continue
            if stripped == "#NO_APP":
                in_asm = False
                line.kind = "opaque"
                continue
            if not stripped or stripped.startswith("#") or LABEL.match(stripped):
                continue
            if stripped.startswith("."):
                if stripped.split()[0] in (".byte", ".word", ".short", ".long", ".int", ".quad",
                                           ".value", ".zero", ".fill", ".skip", ".space",
                                           ".ascii", ".asciz", ".string", ".insn"):
                    line.kind = "opaque"
                continue
            code = stripped.split("#", 1)[0].strip()
            mnemonic, operands = mnemonic_of(code)
            if in_asm:
                # What a person wrote: it may read anything; a jump goes
                # anywhere, a return is not this function's.
                if mnemonic in ("vzeroupper", "vzeroall"):
                    line.kind = mnemonic
                elif mnemonic.startswith("j") or mnemonic.startswith("loop"):
                    line.kind = "scatter"
                elif mnemonic.startswith("ret") or mnemonic.startswith("iret"):
                    line.kind = "leaves"
                else:
                    line.kind = "opaque"
                    self.operands(line, mnemonic, operands)
                continue
            self.classify(line, lines, i, code, mnemonic, operands)

    def operands(self, line: Line, mnemonic: str, operands: str) -> None:
        ops = split_operands(operands)
        if not ops or not mnemonic.startswith("v"):
            return
        last = ops[-1]
        destination = last.split("{", 1)[0].strip()
        merges = "{%k" in last and "{z}" not in last
        for op in ops[:-1]:
            line.reads += wide_registers(op)
        if re.fullmatch(r"%[yz]mm\d+", destination):
            n = int(destination[4:])
            if n < 16:
                line.writes.append(n)
                if merges or READS_DESTINATION.match(mnemonic):
                    line.reads.append(n)
        elif re.fullmatch(r"%xmm\d+", destination):
            n = int(destination[4:])
            if n < 16:
                line.narrow_writes.append(n)
            line.reads += wide_registers(last)
        else:
            # A memory or mask destination: every wide register named is read.
            line.reads += wide_registers(last)

    def classify(self, line: Line, lines: list[str], at: int, code: str, mnemonic: str,
                 operands: str) -> None:
        if mnemonic in ("vzeroupper", "vzeroall"):
            line.kind = mnemonic
        elif mnemonic in ("ret", "retq", "retl") or code == "jmp __x86_return_thunk":
            line.kind = "return"
        elif mnemonic in ("ud2", "hlt") or mnemonic.startswith(("iret", "sysret", "ljmp", "lret")):
            line.kind = "leaves"
        elif mnemonic in ("call", "callq", "calll"):
            block = block_behind(lines, at)
            if block["ordinary"]:
                line.kind = "call"
                line.wide_args, line.wide_ret, line.fp_args = block["wide_args"], block["wide_ret"], block["fp"]
            else:
                line.kind = "unknown_call"
        elif mnemonic in ("jmp", "jmpq", "jmpl"):
            block = block_behind(lines, at)
            if block["tail"]:
                line.kind = "tail"
                line.wide_args, line.fp_args = block["wide_args"], block["fp"]
            elif operands in self.labels:
                line.kind, line.target = "jump", operands
            elif operands.startswith("*"):
                line.kind = "scatter"
            else:
                line.kind = "leaves"
        elif (mnemonic.startswith("j") and len(mnemonic) > 1) or mnemonic.startswith("loop"):
            block = block_behind(lines, at)
            if block["tail"]:
                line.kind = "cond_tail"
                line.wide_args, line.fp_args = block["wide_args"], block["fp"]
            elif operands in self.labels:
                line.kind, line.target = "branch", operands
            else:
                line.kind = "branch_out"
        elif mnemonic.startswith("xrstor"):
            line.kind = "restores"
        else:
            self.operands(line, mnemonic, operands)
            if line.reads or line.writes or line.narrow_writes:
                line.kind = "vector"


def functions_of(text: str) -> list[Function]:
    lines = text.split("\n")
    starts = [i for i, line in enumerate(lines)
              if FUNCTION_LABEL.match(line) and not line.startswith(".L")]
    out = []
    for n, start in enumerate(starts):
        end = starts[n + 1] if n + 1 < len(starts) else len(lines)
        name = FUNCTION_LABEL.match(lines[start]).group(1)
        out.append(Function(name, lines[start:end], start + 1))
    return out


class Report:
    def __init__(self, expect_dirty: bool):
        self.expect_dirty = expect_dirty
        self.functions = 0
        self.marked = 0
        self.with_wide = 0
        self.vzeroupper = 0
        self.sites = 0
        self.dirty_sites = 0
        self.wide_reads = 0
        self.failures: list[str] = []

    def fail(self, where: str, function: Function, line: Line, what: str) -> None:
        self.failures.append(f"{where}:{line.number}: {function.name}: {what}\n    {line.text.strip()}")


def check(function: Function, where: str, report: Report) -> None:
    report.functions += 1
    if function.marker is None:
        return
    report.marked += 1
    wide_in, wide_ret = function.marker
    lines = function.lines
    n = len(lines)
    if any(line.reads or line.writes for line in lines):
        report.with_wide += 1
    report.vzeroupper += sum(1 for line in lines if line.kind == "vzeroupper")

    # The state at the head of each line: the may-set of {CLEAN, INHERITED,
    # OWN}, and per register whether it may hold a wide value (`live`) and
    # whether a `vzeroupper` may have zeroed one it held (`zeroed`).
    state = [0] * n
    live = [0] * n
    zeroed = [0] * n
    state[0] = INHERITED if wide_in else CLEAN
    # A wide argument arrives in one of the first eight; which, the text
    # does not say.
    live[0] = 0xFF if wide_in else 0
    work = [0]
    label_lines = sorted(set(function.labels.values()))

    def flow(to: int, s: int, lv: int, zr: int) -> None:
        if to >= n:
            return
        if state[to] | s != state[to] or live[to] | lv != live[to] or zeroed[to] | zr != zeroed[to]:
            state[to] |= s
            live[to] |= lv
            zeroed[to] |= zr
            work.append(to)

    while work:
        i = work.pop()
        line = lines[i]
        s, lv, zr = state[i], live[i], zeroed[i]
        kind = line.kind
        if kind == "vzeroupper":
            s, zr, lv = CLEAN, zr | lv, 0
        elif kind == "vzeroall":
            s, zr, lv = CLEAN, 0, 0
        elif kind == "restores":
            s, zr, lv = OWN, 0, 0xFFFF
        elif kind in ("vector", "opaque"):
            for register in line.writes:
                lv |= 1 << register
                zr &= ~(1 << register)
                s = OWN
            for register in line.narrow_writes:
                # A VEX write of the XMM register: a new, narrow value.
                lv &= ~(1 << register)
                zr &= ~(1 << register)
        elif kind == "call":
            s = OWN if line.wide_args or line.wide_ret else CLEAN
            lv, zr = (1 if line.wide_ret else 0), 0
        if kind == "jump":
            flow(function.labels[line.target], s, lv, zr)
        elif kind == "branch":
            flow(i + 1, s, lv, zr)
            flow(function.labels[line.target], s, lv, zr)
        elif kind == "scatter":
            for label in label_lines:
                flow(label, s, lv, zr)
        elif kind in ("return", "tail", "leaves"):
            pass
        else:
            flow(i + 1, s, lv, zr)

    for i, line in enumerate(lines):
        if state[i] == 0:
            continue
        kind = line.kind
        # value: a wide read of a register a vzeroupper may have zeroed.
        reads = list(line.reads)
        if kind in ("call", "tail", "cond_tail") and line.wide_args:
            reads += list(range(min(line.fp_args, 8)))
        if kind == "return" and wide_ret:
            reads.append(0)
        if kind == "opaque" and line.text.strip() != "#NO_APP":
            pass
        report.wide_reads += len(reads)
        for register in reads:
            if zeroed[i] >> register & 1:
                report.fail(where, function, line,
                            f"reads %ymm{register} above bit 127 after a vzeroupper zeroed it")
                break
        # clean: the sites.
        site_dirty = None
        if kind in ("call", "tail", "cond_tail") and not line.wide_args:
            site_dirty = state[i] & DIRTY != 0
        elif kind == "return" and not wide_ret:
            site_dirty = state[i] & OWN != 0
        if site_dirty is not None:
            report.sites += 1
            report.dirty_sites += int(site_dirty)
            if site_dirty and not report.expect_dirty:
                what = {"call": "a call", "tail": "a sibling call", "cond_tail": "a conditional sibling call",
                        "return": "a return"}[kind]
                report.fail(where, function, line, f"{what} may be reached with the upper halves in use")


WIDE_STORE = re.compile(r"^\s+v\w+\s+%[yz]mm(\d+),\s*[-\w]*\(")


def plant(text: str) -> str:
    """A `vzeroupper` in front of the first store of a wide register 0..15 in
    each function: what the store writes is then zeroed above bit 127."""
    out, planted = [], False
    for line in text.split("\n"):
        if FUNCTION_LABEL.match(line) and not line.startswith(".L"):
            planted = False
        match = WIDE_STORE.match(line)
        if match and int(match.group(1)) < 16 and not planted:
            out.append("    vzeroupper")
            planted = True
        out.append(line)
    return "\n".join(out)


def compile_to_text(lccc: str, source: Path, flags: list[str], scratch: Path) -> str:
    out = scratch / (source.stem + ".s")
    done = subprocess.run([lccc, *flags, "-S", str(source), "-o", str(out)],
                          capture_output=True, text=True)
    if done.returncode != 0:
        sys.exit(f"{source}: {lccc} {' '.join(flags)} failed:\n{done.stderr}")
    return out.read_text()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--lccc", help="the compiler, for C inputs")
    parser.add_argument("--control", choices=("missing", "planted"),
                        help="break the text first; the run passes when the break is found")
    parser.add_argument("--min-vzeroupper", type=int, default=0,
                        help="fail when fewer `vzeroupper` than this were seen")
    parser.add_argument("--min-sites", type=int, default=0,
                        help="fail when fewer sites than this were looked at")
    parser.add_argument("--quiet", action="store_true")
    parser.add_argument("inputs", nargs="+", type=Path)
    argv = sys.argv[1:]
    flags: list[str] = []
    if "--" in argv:
        at = argv.index("--")
        argv, flags = argv[:at], argv[at + 1:]
    args = parser.parse_args(argv)
    report = Report(args.control == "missing")
    with tempfile.TemporaryDirectory(prefix="lccc-vzeroupper-") as scratch:
        for source in args.inputs:
            if source.suffix == ".s":
                text = source.read_text()
            else:
                if not args.lccc:
                    parser.error(f"{source}: --lccc is needed for a C file")
                text = compile_to_text(args.lccc, source, flags, Path(scratch))
            if args.control == "missing":
                text = "\n".join(line for line in text.split("\n") if line.strip() != "vzeroupper")
            elif args.control == "planted":
                text = plant(text)
            for function in functions_of(text):
                check(function, str(source), report)
    summary = (f"vzeroupper-placement: {report.functions} functions, {report.marked} placed in, "
               f"{report.with_wide} with a wide register, {report.vzeroupper} vzeroupper, "
               f"{report.sites} sites ({report.dirty_sites} reached dirty), {report.wide_reads} wide reads")
    if args.control == "missing":
        ok = report.dirty_sites > 0 and not report.failures
        if not ok:
            print("FAIL: with every vzeroupper taken out no site is found dirty: "
                  "the reader would not have seen a missing one")
        summary += f"; control: {report.dirty_sites} sites found dirty without them"
    elif args.control == "planted":
        ok = bool(report.failures)
        if not ok:
            print("FAIL: a vzeroupper in front of a wide store is not found: "
                  "the reader would not have seen a wrong one")
        summary += f"; control: {len(report.failures)} planted ones found"
    else:
        for failure in report.failures[:40]:
            print("FAIL: " + failure)
        ok = not report.failures
    if report.vzeroupper < args.min_vzeroupper:
        print(f"FAIL: {report.vzeroupper} vzeroupper seen, at least {args.min_vzeroupper} expected")
        ok = False
    if report.sites < args.min_sites:
        print(f"FAIL: {report.sites} sites looked at, at least {args.min_sites} expected")
        ok = False
    if not args.quiet or not ok:
        print(summary + (", PASS" if ok else ", FAIL"))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
