#!/usr/bin/env python3
"""Arena helper: per-address Callgrind profile of one binary's `main`.

Parses a `--dump-instr=yes` Callgrind output, keeps only the entry whose
resolved `fn=` name is `main`, and prints the hottest addresses together with
the disassembled instruction at each address.

Callgrind names functions by `(id) name` on first mention and by the bare
`(id)` afterwards, so the parser resolves every id to its name once and
matches on the resolved name.
"""
from __future__ import annotations

import re
import subprocess
import sys

NAME_RE = re.compile(r"^\((\d+)\)\s*(.*)$")


def parse(path: str, want: str) -> dict[int, int]:
    names: dict[str, str] = {}
    counts: dict[int, int] = {}
    current = ""
    base = 0
    for raw in open(path, errors="replace"):
        line = raw.rstrip("\n")
        if line.startswith(("fl=", "fi=", "fe=", "ob=", "cob=", "cfn=", "cfl=",
                            "cfi=", "calls=", "jump=", "jcnd=")):
            m = NAME_RE.match(line[4:])
            if m and m.group(2):
                names[m.group(1)] = m.group(2)
            continue
        if line.startswith("fn="):
            body = line[3:]
            m = NAME_RE.match(body)
            if m:
                if m.group(2):
                    names[m.group(1)] = m.group(2)
                current = names.get(m.group(1), "")
            else:
                current = body
            base = 0
            continue
        # With --dump-instr=yes the record is `<instr-pos> <line> <cost>`;
        # without it, `<line> <cost>`.
        m = re.match(r"^(0x[0-9a-f]+|\+\d+|-\d+|\*)\s+(\d+)(?:\s+(\d+))?$", line)
        if not m or not current:
            continue
        addr = m.group(1)
        if addr.startswith("0x"):
            base = int(addr, 16)
        elif addr != "*":
            base += int(addr)
        cost = int(m.group(3)) if m.group(3) is not None else int(m.group(2))
        if current == want:
            counts[base] = counts.get(base, 0) + cost
    return counts


def disasm(binary: str) -> dict[int, str]:
    out = subprocess.run(["objdump", "-d", "--no-show-raw-insn", binary],
                         capture_output=True, text=True).stdout
    table: dict[int, str] = {}
    for line in out.splitlines():
        head, _, rest = line.partition(":")
        head = head.strip()
        if not head or not all(c in "0123456789abcdefABCDEF" for c in head):
            continue
        try:
            table[int(head, 16)] = rest.strip()
        except ValueError:
            continue
    return table

def main() -> int:
    cg, binary = sys.argv[1], sys.argv[2]
    want = sys.argv[3] if len(sys.argv) > 3 else "main"
    top = int(sys.argv[4]) if len(sys.argv) > 4 else 20
    counts = parse(cg, want)
    if not counts:
        print("no samples for", want)
        return 1
    table = disasm(binary)
    print(f"total Ir in {want}: {sum(counts.values()):,}")
    for addr, n in sorted(counts.items(), key=lambda kv: -kv[1])[:top]:
        print(f"  0x{addr:x}: {n:>12,}  {table.get(addr, '?')}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
