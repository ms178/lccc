"""Pointer-IV codegen contracts after bounded early-exit unrolling.

Each guarded iteration must load both SysV argument arrays through the same
index/displacement; different iterations may use different derived indices.
The rolled gate separately counts the one loop-carried increment.
"""
from __future__ import annotations

import argparse
from pathlib import Path
import re


def function_body(assembly: str, name: str = 'compare256_64') -> str:
    match = re.search(rf'^{re.escape(name)}:.*?^\.size\s+{re.escape(name)},[^\n]*$',
                      assembly, re.M | re.S)
    if not match:
        raise ValueError(f'missing assembly body: {name}')
    return match.group()


def load_operands(body: str, factor: int) -> list[str]:
    loads = re.findall(r'^\s*movq\s+([^\n]+\)),\s*%r\w+\s*$', body, re.M)
    if len(loads) != factor * 2:
        raise ValueError(f'expected {factor} pairs of word loads, got {len(loads)} loads')
    return loads


def require_indexed_pairs(body: str, factor: int) -> None:
    loads = load_operands(body, factor)
    for start in range(0, len(loads), 2):
        pair = [re.fullmatch(r'(-?\d*)\((%rdi|%rsi),\s*(%r\w+)(?:,\s*1)?\)',
                             operand) for operand in loads[start:start + 2]]
        if not all(pair):
            raise ValueError('an array load lost its indexed address')
        left, right = (match.groups() for match in pair)
        if {left[1], right[1]} != {'%rdi', '%rsi'} or (left[0], left[2]) != (right[0], right[2]):
            raise ValueError('the arrays do not share an index/displacement within an iteration')
    # The input pointers must stay invariant, not secretly retain per-array
    # loop steps. An ABI-argument copy/recoloring needs a reviewed new shape.
    if re.search(r'^\s*[a-z]+\s+[^\n]*,\s*%(?:rdi|rsi|edi|esi)\s*$', body, re.M):
        raise ValueError('an array base is modified instead of remaining loop invariant')


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--on', type=Path, required=True)
    parser.add_argument('--off', type=Path, required=True)
    parser.add_argument('--factor', type=int, choices=(2, 4, 8), required=True)
    args = parser.parse_args()
    on = function_body(args.on.read_text())
    off = function_body(args.off.read_text())
    require_indexed_pairs(on, args.factor)
    # Missing/truncated output is not a successful negative control.
    load_operands(off, args.factor)
    try:
        require_indexed_pairs(off, args.factor)
    except ValueError:
        pass
    else:
        raise ValueError('disabling pointer-IV collapse retained the indexed shape')
    print(f'PASS: {args.factor} guarded load pairs share per-iteration indices; pass-off differs')


if __name__ == '__main__':
    try:
        main()
    except ValueError as error:
        raise SystemExit(f'FAIL: {error}')
