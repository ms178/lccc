#!/usr/bin/env python3
"""Differential test of vector values through calls (x86-64 SysV), against GCC.

A GNU C vector is passed and returned in one SSE register (16 bytes; 32 bytes
under AVX), on the stack once the eight registers are taken, and in memory
when the ISA has no register for it.  lccc carries such a value as an SSA
register value across the call boundary (`passes::vec_ssa`), stages it with
the vector operand loaders and turns a returned-verbatim call into a jump, so
every one of those conventions has to hold from both sides of a call, at
every optimisation level and for every way a program can route a vector into
an argument: a parameter, a computed value, another call's result, a phi, a
loop-carried accumulator, a local whose address escapes, a volatile local, a
struct that wraps a vector, an indirect callee, an unnamed variadic argument.

Each seed generates one program in two translation units:

  callers.c   functions that route vectors into calls (the code under test)
  rest.c      the callees (they hash every argument they receive), `main`
              (it calls every caller and prints one checksum)

and builds it four ways -- both units by GCC (the reference), then lccc for
the callers, for the rest, and for both -- under each flag set.  All four
must print the same checksum.  Values are small integers in every lane and
integer lanes are unsigned, so the arithmetic is exact and has no undefined
behaviour; the checksum does not depend on evaluation order (each caller has
one sequenced call order, see `Gen.expr`).

    scripts/vector_call_differential.py --check --lccc target/fastbuild/lccc --gcc gcc-16
    scripts/vector_call_differential.py --seeds 0..200 --jobs 2 --keep /tmp/vc
"""

import argparse
import concurrent.futures
import os
import random
import shutil
import subprocess
import sys
import tempfile

# name -> (lane C type, lanes, bytes, float?)
VEC = {
    "f4": ("float", 4, 16, True),
    "d2": ("double", 2, 16, True),
    "u4": ("unsigned int", 4, 16, False),
    "q2": ("unsigned long long", 2, 16, False),
    "b16": ("unsigned char", 16, 16, False),
    "s8": ("unsigned short", 8, 16, False),
    "f8": ("float", 8, 32, True),
    "d4": ("double", 4, 32, True),
    "u8": ("unsigned int", 8, 32, False),
    "q4": ("unsigned long long", 4, 32, False),
}
VEC16 = [n for n, v in VEC.items() if v[2] == 16]
VEC32 = [n for n, v in VEC.items() if v[2] == 32]
SCALARS = ["int", "long", "double", "float"]

FLAG_SETS = [
    ["-O0"],
    ["-O1"],
    ["-O2"],
    ["-O3"],
    ["-O2", "-mavx"],
    ["-O2", "-mavx2"],
    ["-O3", "-mavx2"],
    ["-O2", "-fno-optimize-sibling-calls"],
]

HEADER = r"""
#include <stdarg.h>
typedef unsigned long long u64;
%(typedefs)s
struct wf4 { f4 v; };
struct wq4 { q4 v; };
extern u64 trace;
static inline u64 mix(u64 h, u64 x) { return (h ^ (x + 0x9e3779b97f4a7c15ULL + (h << 6) + (h >> 2))) * 0x100000001b3ULL; }
%(helpers)s
"""


def helpers():
    out = []
    for name, (lane, lanes, _bytes, is_float) in VEC.items():
        out.append(
            f"static inline u64 mix_{name}(u64 h, {name} v) {{ for (int i = 0; i < {lanes}; i++) "
            f"h = mix(h, (u64)(long long)v[i]); return h; }}"
        )
        # Lanes are small integers: -8..23 for the float families, 0..31 for the unsigned ones.
        bias = " - 8" if is_float else ""
        out.append(
            f"static inline {name} mk_{name}(u64 h) {{ {name} r; for (int i = 0; i < {lanes}; i++) "
            f"r[i] = ({lane})((int)((h >> (5 * (i % 12))) & 31){bias}); return r; }}"
        )
    return "\n".join(out)


def typedefs():
    return "\n".join(
        f"typedef {lane} {name} __attribute__((vector_size({size})));"
        for name, (lane, _lanes, size, _f) in VEC.items()
    )


class Callee:
    def __init__(self, idx, ret, params, variadic=False):
        self.idx, self.ret, self.params, self.variadic = idx, ret, params, variadic
        self.name = f"c{idx}"

    def proto(self):
        ps = ", ".join(f"{t} p{i}" for i, t in enumerate(self.params)) or "void"
        if self.variadic:
            ps += ", ..."
        return f"{self.ret} {self.name}({ps})"

    def body(self, vec_pool):
        lines = [f"__attribute__((noinline)) {self.proto()} {{", f"    u64 h = {0x1234 + self.idx * 977}ULL;"]
        for i, t in enumerate(self.params):
            lines.append("    " + mix_stmt(t, f"p{i}"))
        if self.variadic:
            # p0 is the count of unnamed vectors, p1 selects their (single) type.
            lines.append("    va_list ap; va_start(ap, p1);")
            lines.append("    for (int i = 0; i < p0; i++) {")
            for k, t in enumerate(vec_pool):
                kw = "if" if k == 0 else "else if"
                lines.append(f"        {kw} (p1 == {k}) h = mix_{t}(h, va_arg(ap, {t}));")
            lines.append("    }")
            lines.append("    va_end(ap);")
        lines.append("    trace = mix(trace, h);")
        if self.ret != "void":
            lines.append(f"    return {make_expr(self.ret, 'h')};")
        lines.append("}")
        return "\n".join(lines)


def mix_stmt(t, e):
    if t in VEC:
        return f"h = mix_{t}(h, {e});"
    if t == "struct wf4":
        return f"h = mix_f4(h, {e}.v);"
    if t == "struct wq4":
        return f"h = mix_q4(h, {e}.v);"
    if t in ("double", "float"):
        return f"h = mix(h, (u64)(long long)({e}));"
    if t.endswith("*"):
        return f"h = mix(h, (u64)*{e});"
    return f"h = mix(h, (u64)({e}));"


def make_expr(t, h):
    if t in VEC:
        return f"mk_{t}({h})"
    if t == "struct wf4":
        return f"(struct wf4){{ mk_f4({h}) }}"
    if t == "struct wq4":
        return f"(struct wq4){{ mk_q4({h}) }}"
    if t in ("double", "float"):
        return f"({t})(int)(({h}) & 1023)"
    if t == "u64":
        return h
    return f"({t})(({h}) & 0xffff)"


class Gen:
    def __init__(self, seed, wide):
        self.r = random.Random(seed)
        self.seed = seed
        self.vecs = VEC16 + (VEC32 if wide else [])
        self.callees = []
        self.callers = []  # (proto, body, call expression for main)
        self.tmp = 0
        self.make_callees()

    # ---- callees -----------------------------------------------------------
    def rand_vec(self):
        return self.r.choice(self.vecs)

    def make_callees(self):
        r = self.r
        idx = 0
        # Every vector type has at least one callee that returns it and takes two of it.
        for t in self.vecs:
            self.callees.append(Callee(idx, t, [t, t]))
            idx += 1
        for _ in range(10):
            n = r.choice([1, 2, 2, 3, 3, 4, 5, 6, 9, 10, 12])
            params = []
            for _ in range(n):
                k = r.random()
                if k < 0.62:
                    params.append(self.rand_vec())
                elif k < 0.70:
                    params.append("struct wf4")
                elif k < 0.74 and "q4" in self.vecs:
                    params.append("struct wq4")
                else:
                    params.append(r.choice(SCALARS))
            ret = r.choice(self.vecs + self.vecs + ["u64", "void", "int", "double", "struct wf4"])
            self.callees.append(Callee(idx, ret, params))
            idx += 1
        # Variadic callees: (count, type selector, [named vector], ...).
        self.var_plain = Callee(idx, "u64", ["int", "int"], variadic=True)
        idx += 1
        self.var_named = Callee(idx, "u64", ["int", "int", self.rand_vec(), "double"], variadic=True)
        self.var_named.va_start_param = "p3"
        idx += 1
        self.callees += [self.var_plain, self.var_named]

    def returning(self, t):
        return [c for c in self.callees if c.ret == t and not c.variadic]

    # ---- expressions -------------------------------------------------------
    def expr(self, t, scope, depth, pre):
        """An expression of type `t`.  Calls are hoisted into `pre` as sequenced
        temporaries, so the order of the callees' side effects on `trace` is the
        same under every compiler."""
        r = self.r
        if t in VEC:
            leaves = [n for n, ty in scope if ty == t]
            k = r.random()
            if depth <= 0 or k < 0.30:
                if leaves and r.random() < 0.85:
                    return r.choice(leaves)
                return f"mk_{t}({r.randrange(1 << 30)}ULL)"
            if k < 0.62:
                is_float = VEC[t][3]
                op = r.choice(["+", "-", "*"] if is_float else ["+", "-", "*", "^", "&", "|"])
                return f"({self.expr(t, scope, depth - 1, pre)} {op} {self.expr(t, scope, depth - 1, pre)})"
            if k < 0.70:
                ints = [n for n, ty in scope if ty in ("int", "long")]
                if ints:
                    c = r.choice(ints)
                    a = self.expr(t, scope, depth - 1, pre)
                    b = self.expr(t, scope, depth - 1, pre)
                    # Both arms are evaluated above (their calls are hoisted), so the
                    # selection is a pure choice between two values.
                    ta, tb = self.fresh(), self.fresh()
                    pre.append(f"{t} {ta} = {a};")
                    pre.append(f"{t} {tb} = {b};")
                    return f"(({c} & {r.choice([1, 2, 4])}) ? {ta} : {tb})"
            if k < 0.76 and not VEC[t][3]:
                same = [o for o in self.vecs if o != t and VEC[o][2] == VEC[t][2] and not VEC[o][3]]
                if same:
                    o = r.choice(same)
                    return f"(({t}){self.expr(o, scope, depth - 1, pre)})"
            cands = self.returning(t)
            c = r.choice(cands)
            return self.call(c, scope, depth - 1, pre)
        if t == "struct wf4":
            return f"(struct wf4){{ {self.expr('f4', scope, depth, pre)} }}"
        if t == "struct wq4":
            return f"(struct wq4){{ {self.expr('q4', scope, depth, pre)} }}"
        leaves = [n for n, ty in scope if ty == t]
        if leaves and r.random() < 0.7:
            v = r.choice(leaves)
            return f"({v} + {r.randrange(7)})" if r.random() < 0.5 else v
        if t in ("double", "float"):
            return f"({t}){r.randrange(100)}"
        return f"({t}){r.randrange(1000)}"

    def fresh(self):
        self.tmp += 1
        return f"t{self.tmp}"

    def call(self, c, scope, depth, pre, tail=False):
        args = [self.expr(t, scope, depth, pre) for t in c.params]
        e = f"{c.name}({', '.join(args)})"
        if tail:
            return e
        if c.ret == "void":
            pre.append(e + ";")
            return None
        tmp = self.fresh()
        pre.append(f"{c.ret} {tmp} = {e};")
        return tmp

    # ---- callers -----------------------------------------------------------
    def params(self, n):
        r = self.r
        ps = []
        for i in range(n):
            k = r.random()
            if k < 0.72:
                ps.append((f"a{i}", self.rand_vec()))
            elif k < 0.86:
                ps.append((f"a{i}", "int"))
            else:
                ps.append((f"a{i}", r.choice(["double", "long"])))
        if not any(t in VEC for _, t in ps):
            ps[0] = ("a0", self.rand_vec())
        if not any(t == "int" for _, t in ps):
            ps.append((f"a{n}", "int"))
        return ps

    def add_caller(self, ret, ps, body):
        name = f"k{len(self.callers)}"
        proto = f"{ret} {name}({', '.join(f'{t} {n}' for n, t in ps)})"
        r = self.r
        args = []
        for _n, t in ps:
            if t in VEC:
                args.append(f"mk_{t}({r.randrange(1 << 30)}ULL)")
            elif t == "int":
                args.append(str(r.randrange(64)))
            elif t == "long":
                args.append(f"{r.randrange(1000)}L")
            elif t.endswith("*"):
                args.append("0")
            else:
                args.append(f"{r.randrange(50)}.0")
        self.callers.append((proto, "{\n" + body + "\n}", ret, f"{name}({', '.join(args)})"))

    def finish(self, ret, e, pre):
        lines = ["    " + p for p in pre]
        if ret == "void":
            if e:
                lines.append(f"    (void){e};")
        else:
            lines.append(f"    return {e};")
        return "\n".join(lines)

    def shape_tail(self):
        """`return c(...)`: the returned-verbatim call (a sibling call when no
        argument is on the stack), arguments from parameters and expressions."""
        r = self.r
        c = r.choice([c for c in self.callees if not c.variadic])
        ps = self.params(r.randrange(1, 7))
        pre = []
        e = self.call(c, ps, r.choice([0, 0, 1, 2]), pre, tail=True)
        if c.ret == "void":
            pre.append(e + ";")
            self.add_caller("void", ps, self.finish("void", None, pre))
        else:
            self.add_caller(c.ret, ps, self.finish(c.ret, e, pre))

    def shape_expr(self):
        """A value computed from nested calls and arithmetic, returned or hashed."""
        r = self.r
        t = self.rand_vec()
        ps = self.params(r.randrange(1, 6))
        pre = []
        e = self.expr(t, ps, r.choice([1, 2, 3]), pre)
        if r.random() < 0.5:
            self.add_caller(t, ps, self.finish(t, e, pre))
        else:
            self.add_caller("u64", ps, self.finish("u64", f"mix_{t}(7, {e})", pre))

    def shape_loop(self):
        """A loop-carried vector that goes through a call every iteration."""
        r = self.r
        t = self.rand_vec()
        ps = self.params(r.randrange(2, 5))
        c = r.choice(self.returning(t))
        pre = []
        init = self.expr(t, ps, 1, pre)
        n = [nm for nm, ty in ps if ty == "int"][0]
        body_pre = []
        scope = ps + [("acc", t)]
        step = self.call(c, scope, 1, body_pre)
        op = r.choice(["=", "+=", "-="] if VEC[t][3] else ["=", "+=", "^="])
        lines = pre + [f"{t} acc = {init};", f"for (int i = 0; i < ({n} & 7) + 1; i++) {{"]
        lines += ["    " + p for p in body_pre]
        lines += [f"    acc {op} {step};", "}"]
        self.add_caller(t, ps, self.finish(t, "acc", lines))

    def shape_branch(self):
        """A vector that reaches a call from two arms (a phi), one of them a call."""
        r = self.r
        t = self.rand_vec()
        ps = self.params(r.randrange(2, 5))
        n = [nm for nm, ty in ps if ty == "int"][0]
        c1 = r.choice(self.returning(t))
        c2 = r.choice(self.returning(t))
        a_pre, b_pre = [], []
        a = self.call(c1, ps, 1, a_pre) if r.random() < 0.7 else self.expr(t, ps, 2, a_pre)
        b = self.expr(t, ps, 2, b_pre)
        lines = [f"{t} v;", f"if ({n} & 1) {{"] + ["    " + p for p in a_pre] + [f"    v = {a};", "} else {"]
        lines += ["    " + p for p in b_pre] + [f"    v = {b};", "}"]
        scope = ps + [("v", t)]
        e = self.call(c2, scope, 1, lines, tail=True)
        self.add_caller(t, ps, self.finish(t, e, lines))

    def shape_memory(self):
        """Vectors that must be in memory at the call: an escaped local, a volatile
        local, an array element, a struct member; and a local changed after it was passed."""
        r = self.r
        t = self.rand_vec()
        ps = self.params(r.randrange(2, 5))
        c = r.choice(self.returning(t))
        n = [nm for nm, ty in ps if ty == "int"][0]
        pre = []
        init = self.expr(t, ps, 1, pre)
        kind = r.randrange(5)
        lines = pre
        if kind == 0:
            lines += [f"{t} loc = {init};", f"poke_{t}(&loc);"]
            scope = ps + [("loc", t)]
        elif kind == 1:
            lines += [f"volatile {t} vol = {init};", f"{t} loc = vol;"]
            scope = ps + [("loc", t)]
        elif kind == 2:
            lines += [f"{t} arr[4];", f"for (int i = 0; i < 4; i++) arr[i] = {init};", f"arr[{n} & 3] = arr[({n} + 1) & 3] + arr[0];", f"{t} loc = arr[({n} + 2) & 3];"]
            scope = ps + [("loc", t)]
        elif kind == 3:
            lines += [f"struct {{ int pad; {t} m; }} agg;", f"agg.m = {init};", "agg.pad = 3;", f"{t} loc = agg.m;"]
            scope = ps + [("loc", t)]
        else:
            lines += [f"{t} loc = {init};"]
            scope = ps + [("loc", t)]
            first = self.call(c, scope, 0, lines)
            lines += [f"loc = loc + {first};"]
        e = self.call(c, scope, 1, lines, tail=True)
        self.add_caller(t, ps, self.finish(t, e, lines))

    def shape_indirect(self):
        """The callee is a function pointer (a parameter or a table entry)."""
        r = self.r
        t = self.rand_vec()
        cands = [c for c in self.returning(t) if c.params == [t, t]]
        c = cands[0]
        ps = self.params(r.randrange(2, 5))
        pre = []
        a = self.expr(t, ps, 1, pre)
        b = self.expr(t, ps, 1, pre)
        n = [nm for nm, ty in ps if ty == "int"][0]
        lines = pre + [f"{t} (*fp)({t}, {t}) = pick_{t}({n});"]
        if r.random() < 0.5:
            self.add_caller(t, ps, self.finish(t, f"fp({a}, {b})", lines))
        else:
            lines += [f"{t} res = fp({a}, {b});"]
            self.add_caller(t, ps, self.finish(t, f"fp(res, {a})", lines))
        self.pick_types.add((t, c.name))

    def shape_variadic(self):
        """Unnamed vector arguments (and a named one before them)."""
        r = self.r
        t = self.rand_vec()
        k = self.vecs.index(t)
        ps = self.params(r.randrange(1, 4))
        cnt = r.choice([1, 2, 3, 7, 8, 9, 10])
        pre = []
        args = [self.expr(t, ps, r.choice([0, 1]), pre) for _ in range(cnt)]
        if r.random() < 0.5:
            e = f"{self.var_plain.name}({cnt}, {k}, {', '.join(args)})"
        else:
            nt = self.var_named.params[2]
            named = self.expr(nt, ps, 1, pre)
            e = f"{self.var_named.name}({cnt}, {k}, {named}, 2.0, {', '.join(args)})"
        self.add_caller("u64", ps, self.finish("u64", e, pre))

    def generate(self):
        r = self.r
        self.pick_types = set()
        shapes = [
            (self.shape_tail, 8),
            (self.shape_expr, 8),
            (self.shape_loop, 3),
            (self.shape_branch, 4),
            (self.shape_memory, 4),
            (self.shape_indirect, 3),
            (self.shape_variadic, 3),
        ]
        for fn, n in shapes:
            for _ in range(n):
                fn()
        r.shuffle(self.callers)
        hdr = HEADER % {"typedefs": typedefs(), "helpers": helpers()}
        protos = [c.proto() + ";" for c in self.callees]
        for t in self.vecs:
            protos.append(f"void poke_{t}({t} *p);")
            protos.append(f"{t} (*pick_{t}(int n))({t}, {t});")
        hdr += "\n".join(protos) + "\n"
        hdr += "\n".join(p + ";" for p, _b, _r, _c in self.callers) + "\n"
        callers = '#include "vc.h"\n' + "\n\n".join(p + "\n" + b for p, b, _r, _c in self.callers) + "\n"
        rest = ['#include "vc.h"', "#include <stdio.h>", "u64 trace = 1;"]
        for c in self.callees:
            body = c.body(self.vecs)
            if c is self.var_named:
                body = body.replace("va_start(ap, p1)", "va_start(ap, p3)")
            rest.append(body)
        for t in self.vecs:
            rest.append(f"__attribute__((noinline)) void poke_{t}({t} *p) {{ *p = *p + mk_{t}(trace); trace = mix_{t}(trace, *p); }}")
            two = [c for c in self.returning(t) if c.params == [t, t]]
            rest.append(
                f"__attribute__((noinline)) {t} (*pick_{t}(int n))({t}, {t}) {{ return n & 1 ? {two[0].name} : {two[-1].name}; }}"
            )
        # With any argument, `main` also prints the running checksum after each
        # caller on stderr: the first line that differs names the caller at fault.
        main = ["int main(int argc, char **argv) {", "    u64 h = 99;", "    (void)argv;"]
        for proto, _b, ret, call in self.callers:
            if ret == "void":
                main.append(f"    {call};")
            elif ret in VEC:
                main.append(f"    h = mix_{ret}(h, {call});")
            elif ret == "struct wf4":
                main.append(f"    h = mix_f4(h, {call}.v);")
            elif ret in ("double", "float"):
                main.append(f"    h = mix(h, (u64)(long long){call});")
            else:
                main.append(f"    h = mix(h, (u64){call});")
            main.append("    h = mix(h, trace);")
            name = call.split("(")[0]
            main.append(f'    if (argc > 1) fprintf(stderr, "{name} %016llx\\n", h);')
        main += ['    printf("%016llx\\n", h);', "    return 0;", "}"]
        rest.append("\n".join(main))
        return hdr, callers, "\n\n".join(rest) + "\n"


def run(cmd, cwd, timeout=120):
    try:
        p = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return 124, "", "timeout"
    return p.returncode, p.stdout, p.stderr


def one_seed(seed, lccc, gcc, flag_sets, keep):
    """Returns (seed, [failure strings], number of comparisons made)."""
    work = tempfile.mkdtemp(prefix=f"vcd{seed}.")
    failures, compared = [], 0
    try:
        gen = Gen(seed, wide=True)
        hdr, callers, rest = gen.generate()
        for name, text in (("vc.h", hdr), ("callers.c", callers), ("rest.c", rest)):
            with open(os.path.join(work, name), "w") as f:
                f.write(text)
        for fi, flags in enumerate(flag_sets):
            objs = {}
            ok = True
            for unit in ("callers", "rest"):
                for cname, cc in (("gcc", gcc), ("lccc", lccc)):
                    obj = f"{unit}.{cname}.{fi}.o"
                    rc, _out, err = run([cc, *flags, "-w", "-c", f"{unit}.c", "-o", obj], work)
                    if rc != 0:
                        failures.append(f"seed {seed} {' '.join(flags)}: {cname} failed to compile {unit}.c: {err.strip()[:300]}")
                        ok = False
                    objs[(unit, cname)] = obj
            if not ok:
                continue
            results = {}
            for a in ("gcc", "lccc"):
                for b in ("gcc", "lccc"):
                    exe = f"p.{a}.{b}.{fi}"
                    rc, _out, err = run([gcc, objs[("callers", a)], objs[("rest", b)], "-o", exe], work)
                    if rc != 0:
                        failures.append(f"seed {seed} {' '.join(flags)}: link {a}/{b} failed: {err.strip()[:300]}")
                        continue
                    rc, out, err = run([os.path.join(work, exe)], work, timeout=20)
                    results[(a, b)] = (rc, out.strip())
            ref = results.get(("gcc", "gcc"))
            if ref is None or ref[0] != 0:
                failures.append(f"seed {seed} {' '.join(flags)}: the GCC reference did not run ({ref})")
                continue
            for key, got in results.items():
                if key == ("gcc", "gcc"):
                    continue
                compared += 1
                if got != ref:
                    failures.append(
                        f"seed {seed} {' '.join(flags)}: callers={key[0]} rest={key[1]}: got {got}, GCC {ref}"
                    )
        if failures and keep:
            dst = os.path.join(keep, f"seed{seed}")
            shutil.rmtree(dst, ignore_errors=True)
            shutil.copytree(work, dst)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return seed, failures, compared


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--lccc", default="target/fastbuild/lccc")
    ap.add_argument("--gcc", default="gcc-16")
    ap.add_argument("--seeds", default="0..24", help="A..B (half-open) or a comma list")
    ap.add_argument("--jobs", type=int, default=2)
    ap.add_argument("--flags", action="append", help="one flag set (quoted); repeatable; default: the built-in matrix")
    ap.add_argument("--keep", help="directory that receives the sources and objects of failing seeds")
    ap.add_argument("--emit", help="write the program of the first seed to this directory and exit")
    ap.add_argument("--check", action="store_true", help="exit 1 on any difference (the default action)")
    a = ap.parse_args()
    if ".." in a.seeds:
        lo, hi = a.seeds.split("..")
        seeds = list(range(int(lo), int(hi)))
    else:
        seeds = [int(s) for s in a.seeds.split(",")]
    if a.emit:
        os.makedirs(a.emit, exist_ok=True)
        hdr, callers, rest = Gen(seeds[0], wide=True).generate()
        for name, text in (("vc.h", hdr), ("callers.c", callers), ("rest.c", rest)):
            with open(os.path.join(a.emit, name), "w") as f:
                f.write(text)
        return 0
    lccc = os.path.abspath(a.lccc)
    gcc = shutil.which(a.gcc) or a.gcc
    flag_sets = [f.split() for f in a.flags] if a.flags else FLAG_SETS
    if a.keep:
        os.makedirs(a.keep, exist_ok=True)
    total_fail, total_cmp = [], 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=a.jobs) as ex:
        for seed, failures, compared in ex.map(lambda s: one_seed(s, lccc, gcc, flag_sets, a.keep), seeds):
            total_cmp += compared
            total_fail += failures
            for f in failures:
                print("FAIL", f, flush=True)
    print(
        f"vector_call_differential: {len(seeds)} programs, {len(flag_sets)} flag sets, "
        f"{total_cmp} comparisons against GCC, {len(total_fail)} failures"
    )
    return 1 if total_fail else 0


if __name__ == "__main__":
    sys.exit(main())
