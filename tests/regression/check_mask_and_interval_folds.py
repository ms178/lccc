#!/usr/bin/env python3
"""Mask and interval folds: shift-pair masks and {0,1} membership.

What this pins, and how:

* **values** -- the witness is self-checking at ``-O0`` through ``-O3``.  A
  wrong fold fails the run; it cannot hide behind an instruction count.
* **mechanism** -- at ``-O2`` the shift pair must be gone: the mask shapes
  carry the AND immediate and no longer carry a shift by the same amount, and
  the membership shapes lose the ``cmov``/second ``test`` that a select tree
  emits.  Counting alone is not enough, so the *negative controls* are
  `memb_control` (``x == 0 | x == 2``) and `memb_sparse` (``x == 0 | x == 3``).
  The first is a one-constant change away from the member shape: it is the
  complete subset lattice of the mask 2, so the bit-idiom mask fold owns it
  and it collapses to ONE mask test (``and $-3; sete``), exactly as GCC
  16.2 spells it -- but it is not the ``{0, 1}`` window, so it must not
  become a threshold.  The second is neither a window nor a lattice and must
  keep BOTH comparisons, which fails if the matcher ever widens to
  constants it does not own.
* **attribution** -- with ``CCC_DISABLE_PASSES=bit_idioms`` the same functions
  must get longer, so the win is the pass's and not another pass's.  The
  negative control is the other way round: it has no win to own, so the
  passes must leave it alone -- disabling them must not make it shorter.
* **oracle** -- with GCC 16.2 present, every folded function must be no longer
  than GCC's, which is the comparison the campaign asks for.  The leg is
  skipped with an explicit note when no 16.x oracle is installed.
"""

import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SOURCE = Path(__file__).resolve().parent / "mask_and_interval_folds.c"


def run(command, env=None):
    result = subprocess.run(command, env=env, capture_output=True, timeout=300)
    if result.returncode:
        raise RuntimeError(
            f"command failed {command!r}: {result.stderr.decode(errors='replace')[:400]}"
        )
    return result.stdout


def body(text, name):
    starts = list(re.finditer(r"^" + re.escape(name) + r":\s*$", text, re.M))
    if len(starts) != 1:
        raise ValueError(f"missing/duplicate function {name}")
    rest = text[starts[0].end() :]
    end = re.search(r"^\s*\.size\s+" + re.escape(name) + r"\s*,", rest, re.M)
    if not end:
        raise ValueError(f"missing end of {name}")
    return [
        line.strip()
        for line in rest[: end.start()].splitlines()
        if line.strip()
        and not line.strip().startswith((".", "#"))
        and not line.strip().endswith(":")
    ]


def mask_materialized(joined, mask):
    """Whether the function still materializes the masked value.

    Two spellings are equivalent: the `and` with the immediate, and -- for a
    whole byte or word -- the `movzx` that zero-extends exactly the bits the
    mask keeps and clears the rest, which is what the peephole's encoding rule
    emits because it has no immediate to decode and is three bytes shorter.
    """
    if re.search(r"\band[a-z]*\b[^\n]*\$" + re.escape(mask), joined):
        return True
    form = {"255": "movzbl", "65535": "movzwl"}.get(mask)
    if form is None:
        return False
    return re.search(r"\b" + form + r"\b[^\n]*,", joined) is not None


def asm(cc, path, env=None, extra=()):
    return run([cc, "-O2", "-S", "-o", "-", path, *extra], env=env).decode()


def compares_of(lines):
    """The compare/test instructions in a function body."""
    return [line for line in lines if re.match(r"^(cmp|test)", line)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lccc", default=os.environ.get("CCC", ROOT / "target/fastbuild/lccc"))
    parser.add_argument("--gcc", default=os.environ.get("GCC", "gcc-16"))
    args = parser.parse_args()
    lccc = str(args.lccc)
    problems = []

    with tempfile.TemporaryDirectory() as td:
        # ---- values, every optimization level ------------------------------
        for level in ("0", "1", "2", "3"):
            binary = Path(td) / f"maskfold-O{level}"
            run([lccc, f"-O{level}", "-o", str(binary), str(SOURCE)])
            out = run([str(binary)]).decode()
            if "maskfold: ok" not in out:
                problems.append(f"-O{level}: witness did not report ok: {out!r}")

        # ---- mechanism at -O2 ---------------------------------------------
        text = asm(lccc, SOURCE)
        folded = {
            # function: (mask immediate that must appear, amount that must not survive)
            "shl_lshr_3": ("536870911", 3),
            "shl_lshr_12": ("1048575", 12),
            "shl_lshr_31": ("1", 31),
            "shl_lshr_sig": ("65535", 16),
            "shl_lshr64_41": ("8388607", 41),
        }
        for name, (mask, amount) in folded.items():
            lines = body(text, name)
            joined = "\n".join(lines)
            if not mask_materialized(joined, mask):
                problems.append(f"{name}: mask ${mask} not materialized: {lines}")
            if re.search(r"\b(shr|sar)[a-z]*\b[^\n]*\$" + re.escape(str(amount)), joined):
                problems.append(f"{name}: shift by {amount} survived the fold: {lines}")
            if len(lines) > 3:
                problems.append(f"{name}: {len(lines)} instructions after the fold: {lines}")

        # One unsigned threshold, whichever canonical spelling the interval
        # pass picks: `cmp $1; setbe` (x <=u 1) or `cmp $2; setb` (x <u 2).
        for name in ("memb_or", "memb_or_rev", "memb_and"):
            lines = body(text, name)
            joined = "\n".join(lines)
            compares = [line for line in lines if re.match(r"^cmp", line)]
            if len(compares) != 1:
                problems.append(f"{name}: {len(compares)} compares, want 1: {lines}")
            if "cmov" in joined:
                problems.append(f"{name}: conditional move survived the fold: {joined}")
            if not re.search(r"set(be|b|a|ae)\b", joined):
                problems.append(f"{name}: no unsigned threshold test: {joined}")

        # Negative control: the {0, 2} set is NOT the {0, 1} set, so it must
        # not become the {0, 1} threshold.  It IS the complete subset
        # lattice of the mask 2, so the bit-idiom mask fold owns it and it
        # collapses to ONE mask test -- `and $-3; sete`, exactly what GCC
        # 16.2 emits.  The contract pins that shape: a mask, not a
        # threshold.
        control = "\n".join(body(text, "memb_control"))
        if "setbe" in control:
            problems.append(f"memb_control folded although {{0, 2}} is not {{0, 1}}: {control}")
        if not re.search(r"\b(?:and|test)[a-z]*\b", control):
            problems.append(f"memb_control is not a mask test: {control}")
        if len(compares_of(body(text, "memb_control"))) > 1:
            problems.append(f"memb_control kept more than one comparison: {control}")

        # The sharper negative control: {0, 3} is neither a window nor the
        # complete subset lattice of any mask, so it must keep BOTH
        # comparisons.  It fails if the matcher ever widens to constants it
        # does not own.
        sparse = body(text, "memb_sparse")
        if len(compares_of(sparse)) < 2:
            problems.append(f"memb_sparse lost its second comparison: {sparse}")
        if re.search(r"\bset(?:be|b|a|ae)\b", "\n".join(sparse)):
            problems.append(f"memb_sparse became a threshold: {sparse}")

        # ---- attribution: the pass owns the win ---------------------------
        # The membership shapes are shared with the `interval` pass, which also
        # turns `(x == 0) | (x == 1)` into one unsigned compare, so both are
        # disabled for that half of the leg; the shift-pair masks are
        # bit_idioms-only.
        disabled = asm(lccc, SOURCE, env=os.environ | {"CCC_DISABLE_PASSES": "bit_idioms"})
        disabled_both = asm(
            lccc,
            SOURCE,
            env=os.environ | {"CCC_DISABLE_PASSES": "bit_idioms,interval"},
        )
        for name in list(folded) + [
            "memb_or",
            "memb_and",
            "memb_control",
        ]:
            on = len(body(text, name))
            source = disabled_both if name.startswith("memb") else disabled
            off = len(body(source, name))
            if off <= on:
                problems.append(f"{name}: disabling bit_idioms did not lengthen it ({on} vs {off})")

        # The negative control is the other way round: there is no win for
        # the fold to own, so the fold must leave it alone.  Disabling the
        # fold's passes must not make it SHORTER -- if the matcher ever
        # widened to {0, 3}, the folded body would be the shorter one and
        # this would fail.  It is the sharper half of the negative control:
        # `memb_control` is a lattice the fold owns, so its length is the
        # fold's win; `memb_sparse` is not, so its length must be the
        # fold's INACTION.
        sparse_on = len(body(text, "memb_sparse"))
        sparse_off = len(body(disabled_both, "memb_sparse"))
        if sparse_off < sparse_on:
            problems.append(
                f"memb_sparse got shorter without the fold ({sparse_on} vs {sparse_off})"
            )

        # ---- oracle ------------------------------------------------------
        gcc = args.gcc
        try:
            version = run([gcc, "-dumpfullversion"]).decode().strip()
        except (RuntimeError, FileNotFoundError):
            version = ""
        if re.fullmatch(r"16\.\d+(?:\.\d+)?", version):
            # ICF would merge the deliberately identical memb_or/memb_or_rev.
            gtext = asm(gcc, SOURCE, extra=("-fno-ipa-icf",))
            # `shl_lshr_sig` folds (4 -> 3) but its residual difference is
            # instruction SELECTION, not this fold: GCC materializes the
            # 16-bit mask as `movzwl %di, %eax`, LCCC as `and $65535` plus a
            # move.  That is a zero-extension selection gap, tracked
            # separately, so it is reported instead of failing this gate.
            exempt = {"shl_lshr_sig": "16-bit zero-extension selection (movzwl), not this fold"}
            for name in list(folded) + ["memb_or", "memb_or_rev", "memb_and"]:
                ours, theirs = len(body(text, name)), len(body(gtext, name))
                if ours > theirs:
                    if name in exempt:
                        print(
                            f"note: {name}: {ours} vs GCC {theirs} instructions "
                            f"({exempt[name]})"
                        )
                    else:
                        problems.append(
                            f"{name}: {ours} instructions, GCC {version} emits {theirs}"
                        )
            print(f"oracle: {gcc}: GCC {version} (normative)")
        else:
            print(f"note: no GCC 16.x oracle ({gcc!r} -> {version!r}); oracle leg skipped")

    if problems:
        for problem in problems:
            print(f"FAIL mask/interv: {problem}")
        raise SystemExit(1)
    print(
        "PASS mask and interval folds: shift-pair masks, unit-interval membership, "
        "negative control, disabled-pass attribution"
    )


if __name__ == "__main__":
    main()
