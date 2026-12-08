#!/usr/bin/env python3
"""Transparent-union function-pointer and call conversions: lccc agrees with GCC 16.2.

Every row under ``tests/regression/transparent_union_conversions/`` is compiled
with ``-std=gnu17 -c`` by GCC 16.2 and by LCCC. The verdict of each row (accept
= rc 0, reject = rc 1 with an ``error`` diagnostic) is pinned here, measured on
GCC 16.2. The check fails when:

* GCC's live verdict drifts from the pin (the oracle changed, or the pin is wrong);
* LCCC's verdict differs from the pin, or LCCC crashes instead of diagnosing;
* a row in KNOWN_GAPS is no longer a divergence (remove it: the list is a ratchet);
* the accept/reject counts differ from the pinned totals (a vacuous pass).

KNOWN_GAPS are pre-existing LCCC defects, not transparent-union defects:
two distinct anonymous records named by a redeclaration (GCC rejects a
conflicting redeclaration, LCCC accepts). They stay listed, counted and
reviewed until the redeclaration check compares anonymous record identity.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
CASES_DIR = ROOT / "tests" / "regression" / "transparent_union_conversions"

# (file, pinned verdict measured on GCC 16.2)
CASES = [
    ("h1.c", "accept"),
    ("h2.c", "reject"),
    ("h3.c", "reject"),
    ("h4.c", "reject"),
    ("h5.c", "reject"),
    ("key.c", "reject"),
    ("neg1.c", "accept"),
    ("neg2.c", "accept"),
    ("neg3.c", "accept"),
    ("p1.c", "accept"),
    ("p2.c", "reject"),
    ("p3.c", "accept"),
    ("p4.c", "reject"),
    ("p5.c", "accept"),
    ("plainre.c", "reject"),
    ("s1.c", "accept"),
    ("s2.c", "accept"),
    ("s3.c", "reject"),
    ("s4.c", "reject"),
    ("s5.c", "reject"),
    ("s6.c", "accept"),
    ("structre.c", "reject"),
    ("two.c", "reject"),
    ("n01.c", "reject"),
    ("n10.c", "reject"),
    ("n11.c", "reject"),
    ("n12.c", "reject"),
    ("n13.c", "accept"),
    ("n14.c", "accept"),
    ("n15.c", "reject"),
    ("n16.c", "reject"),
    ("n17.c", "reject"),
    ("n18.c", "reject"),
    ("n19.c", "reject"),
    ("n02.c", "reject"),
    ("n20.c", "reject"),
    ("n21.c", "reject"),
    ("n22.c", "accept"),
    ("n23.c", "accept"),
    ("n24.c", "reject"),
    ("n25.c", "accept"),
    ("n26.c", "reject"),
    ("n27.c", "accept"),
    ("n28.c", "reject"),
    ("n03.c", "reject"),
    ("n04.c", "reject"),
    ("n05.c", "accept"),
    ("n06.c", "reject"),
    ("n07.c", "reject"),
    ("n08.c", "reject"),
    ("n09.c", "reject"),
]
KNOWN_GAPS = ["key.c", "plainre.c", "structre.c"]
PINNED_ACCEPT = 17
PINNED_REJECT = 34


def verdict(compiler, path):
    """(verdict, rc, stderr). A crash or a rejection without ``error`` is a failure."""
    proc = subprocess.run(
        [compiler, "-std=gnu17", "-c", str(path), "-o", os.devnull],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if proc.returncode == 0:
        return "accept", 0, proc.stderr
    return "reject", proc.returncode, proc.stderr


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lccc", default=str(ROOT / "target/fastbuild/lccc"))
    parser.add_argument("--gcc", default="gcc-16")
    parser.add_argument("--json", default="")
    args = parser.parse_args(argv)

    problems = []
    rows = []
    accepts = rejects = 0
    for fname, pinned in CASES:
        path = CASES_DIR / fname
        if not path.is_file():
            problems.append(f"{fname}: missing fixture")
            continue
        gcc_v, gcc_rc, _ = verdict(args.gcc, path)
        lccc_v, lccc_rc, lccc_err = verdict(args.lccc, path)
        if gcc_v != pinned:
            problems.append(f"{fname}: GCC 16.2 verdict {gcc_v} drifted from pinned {pinned}")
        if lccc_v == "reject" and (lccc_rc != 1 or "error" not in lccc_err):
            problems.append(f"{fname}: LCCC rejected without a diagnostic (rc {lccc_rc})")
        if fname in KNOWN_GAPS:
            if lccc_v == pinned:
                problems.append(f"{fname}: known gap closed; remove it from KNOWN_GAPS")
            elif lccc_v != "accept" or pinned != "reject":
                problems.append(f"{fname}: known gap changed shape (lccc {lccc_v})")
        elif lccc_v != pinned:
            problems.append(f"{fname}: LCCC {lccc_v} but pinned {pinned} (GCC {gcc_v})")
        accepts += pinned == "accept"
        rejects += pinned == "reject"
        rows.append({"file": fname, "pinned": pinned, "gcc": gcc_v, "lccc": lccc_v,
                     "known_gap": fname in KNOWN_GAPS})

    if (accepts, rejects) != (PINNED_ACCEPT, PINNED_REJECT):
        problems.append(f"row counts {accepts}/{rejects} differ from pinned "
                        f"{PINNED_ACCEPT}/{PINNED_REJECT}")
    if args.json:
        Path(args.json).write_text(json.dumps({"rows": rows, "problems": problems}, indent=1))
    for p in problems:
        print("FAIL", p)
    matched = sum(1 for r in rows if r["lccc"] == r["pinned"])
    print(f"{len(rows)} rows ({accepts} accept, {rejects} reject); "
          f"LCCC matches pin on {matched}; known gaps {len(KNOWN_GAPS)}")
    if problems:
        return 1
    print("PASS transparent-union conversions agree with GCC 16.2")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
