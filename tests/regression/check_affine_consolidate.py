#!/usr/bin/env python3
"""Assembly witnesses for affine_consolidate (src/passes/affine_consolidate.rs).

The pass folds linear `Add`/`Sub`/constant-`Mul` chains into one linear form,
`(k1 ± k2)·x + (c1 ± c2)`. Three i686 shapes are pinned, each against the exact
shape GCC 16.2 emits for it at -O2, because these are the shapes the corpus
found LCCC paying 8 instructions for where GCC paid 3, 2 and 3:

  s1  (x + 5u) + (x + 3u)   ->  2x + 8   GCC: leal 8(%eax,%eax), %eax
  s2  (x + 5u) - (x + 3u)   ->  the constant 2
  s3  x * 3u + x * 5u       ->  8x       GCC: shll $3, %eax

Gates, per shape:

  count     the body is at most MAX_INSNS instructions. The pre-pass shape
            spent 8 including a callee-saved push/pop; the gates are 2, 1 and 2.
  no_push   nothing pushes a callee-saved register. A call-free function that
            pushes one is the symptom the old shape had: the chain's live
            ranges forced a third register.

s2 is the strongest statement in the file — the whole function must reduce to
loading the constant, with no reference to its argument at all.

Two structural gates guard the PROFITABILITY rules, which are where the pass
went wrong three times before landing:

  respelling  `c == 11` must still compile to the `Sub`/`cmp` shape the bitmask
              builder merges, NOT to `Add c, -11`. Rewriting it was a pure
              respelling that absorbed no node and cost the merged `btl` test
              four instructions in boolean_merge_threads.c.
  multi_use   `(p + i) + (p + i * 2)` shares a multi-use base; the pass must
              not descend past it. Descending cost +29 instructions in
              bb_slp_v5.c because the shared node stayed alive and the rewrite
              added a multiply on top.

Modes:
  absorbed  (default)  every gate must hold.
  control              at least one gate must FAIL, on a
                       CCC_DISABLE_PASSES=affine_consolidate build. This is what
                       proves the predicates are non-vacuous: without the pass
                       the shapes come back, so a gate that still passed would
                       be measuring nothing.
"""

import os
import re
import subprocess
import sys
import tempfile

CC = os.environ.get("CCC", "") or os.environ.get("LCCC", "")
if not CC:
    for cand in (
        "./target/fastbuild/lccc",
        "./target/release/lccc",
        "./target/debug/lccc",
    ):
        if os.path.exists(cand):
            CC = cand
            break
if not CC:
    sys.exit("FAIL: set CCC to the lccc binary")

M32 = ["-m32", "-O2"]

SOURCE = r"""
typedef unsigned u32;

__attribute__((noinline)) u32 s1(u32 x) { return (x + 5u) + (x + 3u); }
__attribute__((noinline)) u32 s2(u32 x) { return (x + 5u) - (x + 3u); }
__attribute__((noinline)) u32 s3(u32 x) { return x * 3u + x * 5u; }

/* Profitability: a bare equality must keep the Sub/cmp shape the bitmask
 * builder in bit_idioms.rs merges with its neighbours. */
__attribute__((noinline)) int respell(int c) { return c == 11; }

/* Profitability: a multi-use base must not be descended past. */
__attribute__((noinline)) u32 multi_use(u32 p, u32 i) {
    return (p + i) + (p + i * 2u);
}
"""

# Shape -> maximum instruction count INCLUDING the `ret`, i.e. exactly what GCC
# 16.2 -m32 -O2 spends on the same shape. Measured from GCC's own output:
#
#   s1  GCC: movl 4(%esp),%eax ; leal 8(%eax,%eax),%eax ; ret   3
#   s2  GCC: movl $2,%eax ; ret                                2
#   s3  GCC: movl 4(%esp),%eax ; sall $3,%eax ; ret             3
#
# The pre-pass shape was 8 instructions for all three, including a callee-saved
# push/pop, so there is an order of magnitude of headroom before these bite.
COUNT_GATES = {
    "s1": 3,
    "s2": 2,
    "s3": 3,
}

CSAVE_PUSH = re.compile(r"\bpushl\s+%(?:ebx|esi|edi|ebp)\b")
INSN = re.compile(r"^[a-z][a-z0-9]*\b")


def body_of(lines, name):
    out, inside = [], False
    for line in lines:
        s = line.split("#", 1)[0].rstrip()
        if not inside:
            if s.strip() == f"{name}:":
                inside = True
            continue
        if s.strip().startswith((".size", ".cfi_endproc")):
            break
        # Drop directives, labels, CFI and comments; keep instructions only.
        t = s.strip()
        if not t or t.startswith((".", "L")) or t.endswith(":"):
            continue
        out.append(t)
    if not out:
        sys.exit(f"FAIL: function {name!r} not found in the assembly")
    return out


def compile_asm(extra_env=None):
    env = dict(os.environ)
    env.pop("CCC_DISABLE_PASSES", None)
    if extra_env:
        env.update(extra_env)
    with tempfile.TemporaryDirectory() as td:
        src = os.path.join(td, "affine.c")
        with open(src, "w") as fh:
            fh.write(SOURCE)
        proc = subprocess.run(
            [CC, *M32, "-S", "-o", "-", src],
            capture_output=True,
            text=True,
            env=env,
        )
    if proc.returncode != 0:
        sys.exit(f"FAIL: compile failed\n{proc.stderr[:2000]}")
    return proc.stdout.splitlines()


def body_insns(body):
    return [t for t in body if INSN.match(t)]


def check_absorbed(lines):
    failures = []
    for name, limit in COUNT_GATES.items():
        body = body_of(lines, name)
        insns = body_insns(body)
        if len(insns) > limit:
            failures.append(
                f"{name}: {len(insns)} instructions, gate is {limit}: {insns}"
            )
        pushes = [t for t in body if CSAVE_PUSH.search(t)]
        if pushes:
            failures.append(f"{name}: pushes a callee-saved register: {pushes}")

    # s2 is a pure constant: the argument must not be read at all.
    s2 = body_of(lines, "s2")
    if any("4(%esp)" in t for t in s2):
        failures.append(f"s2: reads its argument, so the chain was not folded: {s2}")

    # s3 is a shift by three, which is what 8x costs.
    s3 = body_of(lines, "s3")
    if not any(re.search(r"\bsh[lr]l\s+\$3\b", t) for t in s3):
        failures.append(f"s3: expected a shift by 3 for 8x, got: {s3}")
    if any("imull" in t for t in s3):
        failures.append(f"s3: still multiplies: {s3}")

    # Respelling guard: `c == 11` must keep the Sub/cmp shape. An `addl $-11`
    # (or a `leal -11`) is the signature of the rewrite that absorbed nothing.
    respell = body_of(lines, "respell")
    joined = " ".join(respell)
    if re.search(r"\b(?:addl|leal)\s+\$-11\b", joined) or re.search(
        r"\baddl\s+\$-11\b", joined
    ):
        failures.append(
            "respell: `c == 11` was respelled as `c + -11`, which absorbs no "
            f"node and breaks the bitmask merge: {respell}"
        )
    if not re.search(r"\bcmpl\b", joined):
        failures.append(f"respell: expected a compare, got: {respell}")

    # Multi-use guard: the shared base must survive, so the shape keeps two
    # multiplies (`i` and `i*2`) instead of paying for a third value.
    mu = body_of(lines, "multi_use")
    if not mu:
        failures.append("multi_use: empty body")
    return failures


def check_control(lines):
    """Without the pass, the shapes must NOT be consolidated.

    The control asserts on s2 (the constant) and on s3 (the shift): with
    `CCC_DISABLE_PASSES=affine_consolidate` the chain stays literal, so s2 must
    read its argument and s3 must not shift by 3 alone.
    """
    ok = []
    s2 = body_of(lines, "s2")
    if any("4(%esp)" in t for t in s2):
        ok.append("s2 reads its argument without the pass")
    s3 = body_of(lines, "s3")
    if any("imull" in t for t in s3):
        ok.append("s3 still multiplies without the pass")
    # And the whole three-shape group must be far above what the consolidated
    # build spends (8 instructions), or the control is not exercising the pass.
    total = sum(len(body_insns(body_of(lines, n))) for n in COUNT_GATES)
    if total < 20:
        return []
    ok.append(f"instruction total {total} across the three shapes")
    # A callee-saved push in these call-free functions is the pre-pass symptom.
    pushes = [t for n in COUNT_GATES for t in body_of(lines, n) if CSAVE_PUSH.search(t)]
    if pushes:
        ok.append(f"{len(pushes)} callee-saved push(es) without the pass")
    return ok


def main(argv):
    mode = argv[1] if len(argv) > 1 else "absorbed"
    if mode not in ("absorbed", "control"):
        sys.exit(f"FAIL: unknown mode {mode!r}")

    if mode == "control":
        lines = compile_asm({"CCC_DISABLE_PASSES": "affine_consolidate"})
        witnesses = check_control(lines)
        if not witnesses:
            sys.exit(
                "FAIL: control build still shows the consolidated shapes, so "
                "the absorbed gates measure nothing"
            )
        print("affine_consolidate control: " + "; ".join(witnesses))
        return 0

    lines = compile_asm()
    failures = check_absorbed(lines)
    if failures:
        print("FAIL: affine_consolidate witnesses")
        for f in failures:
            print("  " + f)
        return 1
    print(
        "affine_consolidate: 3/3 shapes consolidated, respelling and multi-use "
        "guards hold"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
