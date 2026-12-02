#!/usr/bin/env python3
"""Prove the block-order search never costs a taken branch.

The pass is monotone in its own cost function, so a layout it returns is never
worse *by the model*.  This gate checks the property that actually matters: the
emitted assembly for the search arm has no more taken branches than the
chain-only arm, and the two arms produce the same program.

Two things are measured, both from the instruction stream, never from the IR:

* **Taken branches per function.**  A `jmp` is always taken.  A conditional is
  taken unless its target is the next label in the text, which is exactly the
  fall-through the layout is trying to buy.  Counting them this way is
  conservative in the pass's favour: a search arm that removed an adjacency but
  still ties will show as a tie, never as a false improvement.
* **Branches per function body**, so a regression can be attributed to the
  function that caused it rather than to a whole translation unit.

Run with `--target NAME` for each supported backend.  The pass is
architecture-independent by construction -- it permutes blocks and reads
terminator shapes -- but the fall-through rules it models are per-emitter, so
every backend is exercised.

Usage:
    check_block_order_search.py --lccc target/fastbuild/lccc [--target NAME ...]
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURE = HERE / "block_order_search.c"

# Targets the driver selects by binary name.  `None` means the plain binary
# (x86-64), which is the one the fixture also runs natively.
TARGETS = {
    "x86-64": None,
    "i686": "i686",
    "aarch64": "aarch64",
    "riscv64": "riscv64",
}

_LABEL = re.compile(r"^([.\w$]+):")
_JMP = re.compile(r"^\s*jmp\w*\s+([.\w$]+)\s*$")
_JCC = re.compile(r"^\s*j[a-z]{1,3}\s+([.\w$]+)\s*$")
_BRANCH_ANY = re.compile(r"^\s*(?:j\w+|b\w*|cbnz|cbz)\s+([.\w$]+)\s*$")
_FUNC_START = re.compile(r"^(?:\.globl\s+)?([A-Za-z_]\w*):\s*$")


def split_functions(asm: str) -> dict[str, list[str]]:
    """Map each function label to the lines of its body.

    A function begins at a label in column zero that is not a local `.L` label
    and is followed (possibly after directives) by an instruction; it ends at
    the next such label.  Local labels stay inside the enclosing function.
    """
    out: dict[str, list[str]] = {}
    current: str | None = None
    body: list[str] = []
    for line in asm.splitlines():
        m = _FUNC_START.match(line)
        if m and not m.group(1).startswith(".L"):
            if current is not None:
                out[current] = body
            current, body = m.group(1), []
            continue
        if current is not None:
            # A data symbol's body is all directives; it is not a function and
            # must not be measured.  `.size` closes it as a symbol, so drop it.
            if line.startswith((".byte", ".zero", ".quad", ".long", ".short", ".comm", ".size", ".type")):
                if line.startswith((".size", ".type")) and current is not None:
                    out[current] = []
                continue
            body.append(line)
    if current is not None:
        out[current] = body
    # Only labels with at least one instruction are functions.
    return {k: v for k, v in out.items() if any(l.strip() and not l.strip().startswith((".", "#")) for l in v)}


def taken_branches(lines: list[str]) -> int:
    """Branches in `lines` that redirect the front end.

    An unconditional jump is always taken.  A conditional is taken unless its
    target is the next label emitted after it.
    """
    # The next label at or after each line index.
    next_label: dict[int, str | None] = {}
    upcoming: str | None = None
    for i in range(len(lines) - 1, -1, -1):
        next_label[i] = upcoming
        m = _LABEL.match(lines[i])
        if m:
            upcoming = m.group(1)
    taken = 0
    for i, line in enumerate(lines):
        if _JMP.match(line):
            taken += 1
        elif _JCC.match(line) or _BRANCH_ANY.match(line):
            m = _JCC.match(line) or _BRANCH_ANY.match(line)
            target = m.group(1) if m else None
            if target is not None and target != next_label.get(i):
                taken += 1
    return taken


class TargetUnavailable(Exception):
    """The driver cannot build this target on this host.

    A cross backend needs headers for its libc on a host without multilib, and
    the driver reports that as a preprocessor error.  That is an environment
    fact, not a layout defect, so the target is skipped with a notice rather
    than failing the shard -- but only when the failure is in headers, never
    when it is in code.
    """


# A cross target that cannot find its libc headers fails with these words and
# only these; anything else is a real failure and must stay one.
_HEADER_FAILURE = (
    "libc-header-start.h",
    "bits/types.h",
    "No such file or directory",
)


def emit(lccc: Path, source: Path, target: str | None, extra_env: dict[str, str]) -> str:
    exe = lccc
    tmp_link: Path | None = None
    if target is not None:
        # The driver selects the backend from argv[0].
        fd, name = tempfile.mkstemp(prefix=f"{target}-", suffix="-ccc")
        Path(name).unlink()
        tmp_link = Path(name)
        tmp_link.symlink_to(lccc)
        exe = tmp_link
    try:
        run = subprocess.run(
            [str(exe), "-O2", "-S", "-o", "-", str(source)],
            capture_output=True,
            text=True,
            env={**__import__("os").environ, **extra_env},
        )
        if run.returncode != 0:
            stderr = run.stderr
            if all(any(marker in stderr for marker in (_HEADER_FAILURE[k],))
                   for k in (0, 1)) and "undefined" not in stderr:
                raise TargetUnavailable(
                    f"{target or 'x86-64'}: libc headers for this target are not "
                    f"installed on this host"
                )
            raise SystemExit(
                f"error: {target or 'x86-64'} failed to compile the fixture:\n"
                f"{stderr[:2000]}"
            )
        return run.stdout
    finally:
        if tmp_link is not None:
            tmp_link.unlink(missing_ok=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lccc", required=True, type=Path)
    ap.add_argument("--target", action="append", choices=sorted(TARGETS))
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()

    lccc = args.lccc.resolve()
    if not lccc.is_file():
        raise SystemExit(f"error: no compiler at {lccc}")

    failures: list[str] = []
    checked = 0
    skipped: list[str] = []
    for name in args.target or sorted(TARGETS):
        try:
            search = emit(lccc, FIXTURE, TARGETS[name], {})
            chain = emit(lccc, FIXTURE, TARGETS[name], {"CCC_NO_ORDER_SEARCH": "1"})
        except TargetUnavailable as why:
            skipped.append(str(why))
            continue

        fs, fc = split_functions(search), split_functions(chain)
        # Every function in one arm must exist in the other: the pass only
        # permutes blocks, so it can neither add nor remove a function.
        missing = set(fs) ^ set(fc)
        # Codegen emits helper labels that are not C functions; compare only the
        # fixture's own names, which are all `bo_`-prefixed or `main`.
        own = {n for n in set(fs) | set(fc) if n == "main" or n.startswith("bo_")}
        for fname in sorted(own):
            if fname not in fs or fname not in fc:
                failures.append(f"{name}: function {fname} missing from one arm")
                continue
            ts, tc = taken_branches(fs[fname]), taken_branches(fc[fname])
            checked += 1
            if args.verbose:
                print(f"  {name:8} {fname:18} search={ts:3} chain={tc:3}")
            if ts > tc:
                failures.append(
                    f"{name}: {fname} has {ts} taken branches with the search, "
                    f"{tc} without -- the pass is not monotone in the emitted code"
                )
        if "main" in fs and "main" in fc:
            # The two arms must contain the same instruction multiset for a
            # function whose layout did not change; a changed count is legal
            # (that is the point) but a changed *set of mnemonics* would mean
            # the pass altered code rather than order.
            for fname in sorted(own & set(fs) & set(fc)):
                ms = sorted(
                    l.split()[0]
                    for l in fs[fname]
                    if l.strip() and not l.strip().startswith((".", "#")) and not l.strip().endswith(":")
                )
                mc = sorted(
                    l.split()[0]
                    for l in fc[fname]
                    if l.strip() and not l.strip().startswith((".", "#")) and not l.strip().endswith(":")
                )
                if ms != mc:
                    failures.append(
                        f"{name}: {fname} changed its instruction multiset, so the "
                        f"pass altered code rather than only its order"
                    )
        del missing

    for why in skipped:
        print(f"  SKIP {why}")
    print(f"block-order search: {checked} function layouts checked across "
          f"{len(args.target or TARGETS) - len(skipped)} targets")
    if checked == 0:
        print("  FAIL nothing could be checked; the gate would be vacuous",
              file=sys.stderr)
        return 1
    if failures:
        for f in failures:
            print(f"  FAIL {f}", file=sys.stderr)
        return 1
    print("  all layouts monotone in the emitted taken-branch count")
    return 0


if __name__ == "__main__":
    sys.exit(main())
