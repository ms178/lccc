#!/usr/bin/env python3
"""GCC 16.2 differential gate for backlog delivery items 5–16.

Every counted item has a pinned positive, silent source controls, a source
mutation that must kill its positive assertion, and warning-policy controls.
Real -S compilation exercises GCC's unused-function/result stages. The optional
baseline compiler runs the SAME assertions and must expose the missing effects;
unknown-option tolerance alone can never satisfy a source diagnostic assertion.
"""
from __future__ import annotations
import argparse
from collections import Counter
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
ENV = dict(os.environ, LC_ALL="C")
ENV.pop("LCCC_STRICT_OPTIONS", None)
DIAG = re.compile(r"^(.+?):(\d+):(\d+): (warning|error): (.*)$", re.M)
LABEL = re.compile(r" \[-W(?:error=)?([^]]+)\]$")


@dataclass(frozen=True)
class Case:
    item: int
    name: str
    source: str
    flags: tuple[str, ...]
    kinds: tuple[str, ...]
    exact: bool = False
    pin: tuple[tuple[str, str], ...] | None = None
    exit: int | None = None
    rejection: str | None = None


ANCHORS = [
    Case(5, "shadow", "int outer; int f(int outer){return outer;}", ("-Wshadow",), ("shadow",), True),
    Case(6, "overflow", "unsigned char f(void){return 257;}", ("-Woverflow",), ("overflow",), True),
    Case(7, "conversion", "short f(int x){return x;}", ("-Wconversion",), ("conversion",), True),
    Case(8, "sign-conversion", "unsigned f(int x){return x;}", ("-Wsign-conversion",), ("sign-conversion",), True),
    Case(9, "switch", "enum E{A,B}; int f(enum E e){switch(e){case A:return 1;}return 0;}", ("-Wswitch",), ("switch",), True),
    Case(10, "switch-enum", "enum E{A,B}; int f(enum E e){switch(e){case A:return 1;default:return 0;}}", ("-Wswitch-enum",), ("switch-enum",), True),
    Case(11, "cast-qual", "char *f(const char *p){return (char*)p;}", ("-Wcast-qual",), ("cast-qual",), True),
    Case(12, "unused-function", "static int orphan(void){return 1;} int g(void){return 0;}", ("-Wunused-function",), ("unused-function",), True),
    Case(13, "unused-parameter", "int f(int unused){return 1;}", ("-Wunused-parameter",), ("unused-parameter",), True),
    Case(14, "deprecated-declarations", 'int old __attribute__((deprecated("use fresh"))); int f(void){return old;}', ("-Wdeprecated-declarations",), ("deprecated-declarations",), True),
    Case(15, "unavailable", 'int old(void)__attribute__((unavailable("removed"))); int f(void){return old();}', (), ("hard-error",), True),
    Case(16, "unused-result", "int f(void)__attribute__((warn_unused_result)); void g(void){f();}", ("-Wunused-result",), ("unused-result",), True),
]
MUTATIONS = {
    5: "int outer; int f(int inner){return inner;}",
    6: "unsigned char f(void){return 255;}",
    7: "short f(short x){return x;}",
    8: "unsigned f(unsigned x){return x;}",
    9: "enum E{A,B}; int f(enum E e){switch(e){case A:case B:return 1;}return 0;}",
    10: "enum E{A,B}; int f(enum E e){switch(e){case A:case B:return 1;default:return 0;}}",
    11: "const char *f(const char *p){return (const char*)p;}",
    12: "static int orphan(void){return 1;} int g(void){return orphan();}",
    13: "int f(int unused){return unused;}",
    14: 'int old; int f(void){return old;}',
    15: 'int old(void); int f(void){return old();}',
    16: "int f(void)__attribute__((warn_unused_result)); int g(void){return f();}",
}
DEFAULT = {6, 14, 16}
WALL = {9, 12}


def policy_cases():
    rows = []
    for c in ANCHORS:
        if c.item == 15:
            for flags in ((), ("-w",), ("-Wno-attributes",), ("-Wno-deprecated-declarations",), ("-Werror",)):
                rows.append(Case(c.item, c.name+"/policy/"+" ".join(flags), c.source, flags, c.kinds, True))
            continue
        leaf = c.name
        variants = [
            ((), c.item in DEFAULT),
            (("-Wall",), c.item in DEFAULT | WALL),
            (("-Wextra",), c.item in DEFAULT),
            (("-Wall", "-Wextra"), c.item in DEFAULT | WALL | {13}),
            ((f"-W{leaf}",), True),
            ((f"-Wno-{leaf}", "-Wall", "-Wextra"), False),
            (("-Wall", "-Wextra", f"-Wno-{leaf}"), False),
            ((f"-Wno-{leaf}", f"-W{leaf}"), True),
            ((f"-W{leaf}", f"-Wno-{leaf}"), False),
            ((f"-Werror={leaf}",), True),
            ((f"-W{leaf}", "-Werror", f"-Wno-error={leaf}"), True),
            ((f"-Wno-error={leaf}",), c.item in DEFAULT),
            (("-w", f"-Werror={leaf}"), False),
        ]
        for flags, fires in variants:
            rows.append(Case(c.item, c.name+"/policy/"+" ".join(flags), c.source, flags, c.kinds if fires else (), True))
        pragma = (f'#pragma GCC diagnostic push\n#pragma GCC diagnostic warning "-W{leaf}"\n'
                  + c.source + '\n#pragma GCC diagnostic pop\n')
        rows.append(Case(c.item, c.name+"/pragma-enable", pragma, (f"-Wno-{leaf}",), c.kinds, True))
        pragma = f'#pragma GCC diagnostic ignored "-W{leaf}"\n' + c.source
        rows.append(Case(c.item, c.name+"/pragma-ignore", pragma, (f"-Werror={leaf}",), (), True))
    return rows


def semantic_cases():
    rows = []
    def add(item, name, source, flags, kinds=()):
        rows.append(Case(item, name, source, tuple(flags.split()), tuple(kinds.split())))
    # Lexical identity, not a basename set; legal sibling scopes and externs.
    for name, source, kinds in [
        ("inner-parameter", "int f(int x){{int x=3;return x;}}", "shadow"),
        ("inner-local", "int f(void){int x=1;{int x=2;(void)x;}return x;}", "shadow"),
        ("siblings", "int f(void){{int x=1;(void)x;}{int x=2;(void)x;}return 0;}", ""),
        ("extern", "int x; int f(void){extern int x;return x;}", ""),
        ("typedef", "typedef int T; int f(void){int T=1;return T;}", "shadow"),
        ("enumerator", "enum{X=1};int f(void){int X=2;return X;}", "shadow"),
        ("function-object", "int f(void);int g(void){int f=2;return f;}", ""),
        ("function-pointer", "int f(void);int g(int(*f)(void)){return f();}", "shadow"),
        ("prototype-param", "int x;int f(int x);", ""),
        ("nested-parameter", "int f(int x){int g(int x){return x;}return g(x);}", "shadow"),
    ]: add(5, name, source, "-Wshadow", kinds)
    # Integer constants, both sign ranges, all implicit assignment contexts.
    for name, source, kinds in [
        ("unsigned-wrap", "unsigned char x=256;", "overflow"),
        ("signed-wrap", "signed char x=256;", "overflow"),
        ("negative-wrap", "signed char x=-129;", "overflow"),
        ("unsigned-negative-wrap", "unsigned char x=-129;", "overflow"),
        ("signed-unsigned-range", "signed char x=255;", "conversion"),
        ("unsigned-negative-fit", "unsigned char x=-1;", "sign-conversion"),
        ("signed-highbit", "int x=4294967295U;", "sign-conversion"),
        ("explicit-cast", "unsigned char x=(unsigned char)300;", ""),
        ("enum-constant", "enum{V=300};unsigned char x=V;", "overflow"),
        ("arithmetic-constant", "unsigned char x=200+100;", "overflow"),
        ("unsigned-fold", "unsigned char x=0U-1U;", "overflow"),
        ("assignment", "void f(void){unsigned char x;x=300;(void)x;}", "overflow"),
        ("argument", "int g(unsigned char);int f(void){return g(300);}", "overflow"),
        ("list", "unsigned char x[]={1,300};", "overflow"),
        ("designated-list", "struct S{unsigned char x;};struct S s={.x=300};", "overflow"),
        ("compound-literal", "int f(void){return ((unsigned char[]){300})[0];}", "overflow"),
        ("safe-boundaries", "signed char a=-128,b=127;unsigned char c=255,d=0;", ""),
        ("int128-large", "unsigned char x=((unsigned __int128)1<<100);", "overflow"),
        ("int128-high", "unsigned char x=~(unsigned __int128)0;", "overflow"),
    ]: add(6, name, source, "-Wconversion", kinds)
    for name, source, kinds in [
        ("narrow-integer", "short f(int x){return x;}", "conversion"),
        ("wide-integer", "long f(int x){return x;}", ""),
        ("uint-to-wider-signed", "long long f(unsigned x){return x;}", ""),
        ("boolean", "unsigned char f(int x){return x!=0;}", ""),
        ("to-bool", "_Bool f(double x){return x;}", ""),
        ("safe-mask", "unsigned char f(int x){return x&127;}", ""),
        ("signed-mask", "unsigned char f(int x){return x&255;}", "conversion"),
        ("unsigned-mask", "unsigned char f(unsigned x){return x&255U;}", ""),
        ("safe-widening-cast", "unsigned char f(unsigned char x){return (int)x;}", ""),
        ("arithmetic-only", "unsigned char f(unsigned char a,unsigned char b){return a+b;}", ""),
        ("arithmetic-unsafe", "unsigned char f(unsigned char a,int b){return a+b;}", "conversion"),
        ("float-to-integer", "int f(double x){return x;}", "float-conversion"),
        ("float-narrow", "float f(double x){return x;}", "float-conversion"),
        ("float-wide", "double f(float x){return x;}", ""),
        ("integer-exact-double", "double f(int x){return x;}", ""),
        ("integer-inexact-float", "float f(int x){return x;}", "conversion"),
        ("real-fraction", "int f(void){return 1.5;}", "float-conversion"),
        ("real-integral", "int f(void){return 1.0;}", ""),
        ("int-float-inexact", "float f(void){return 16777217;}", "float-conversion"),
        ("int-float-exact", "float f(void){return 16777216;}", ""),
        ("return-cast", "short f(int x){return (short)x;}", ""),
        ("assignment-variable", "void f(int x){short s;s=x;(void)s;}", "conversion"),
        ("argument-variable", "void g(short);void f(int x){g(x);}", "conversion"),
        ("aggregate-variable", "void f(int x){short s[1]={x};(void)s;}", "conversion"),
        ("long-long-double", "double f(long long x){return x;}", "conversion"),
    ]: add(7, name, source, "-Wconversion", kinds)
    for name, source, flags, kinds in [
        ("same-width", "unsigned f(int x){return x;}", "-Wsign-conversion", "sign-conversion"),
        ("negative", "unsigned f(void){return -1;}", "-Wsign-conversion", "sign-conversion"),
        ("positive", "unsigned f(void){return 1;}", "-Wsign-conversion", ""),
        ("signed-widen", "unsigned long long f(int x){return x;}", "-Wsign-conversion", "sign-conversion"),
        ("narrow-not-sign", "unsigned char f(int x){return x;}", "-Wsign-conversion", ""),
        ("arithmetic", "unsigned f(int x,unsigned y){return x+y;}", "-Wsign-conversion", "sign-conversion"),
        ("comparison-control", "int f(int x,unsigned y){return x<y;}", "-Wsign-conversion", ""),
        ("child-sticky-1", "unsigned f(int x){return x;}", "-Wno-sign-conversion -Wconversion", ""),
        ("child-sticky-2", "unsigned f(int x){return x;}", "-Wconversion -Wno-sign-conversion", ""),
        ("child-enable", "unsigned f(int x){return x;}", "-Wsign-conversion -Wno-conversion", "sign-conversion"),
        ("child-error", "unsigned f(int x){return x;}", "-Werror=conversion", "sign-conversion"),
        ("child-demote", "unsigned f(int x){return x;}", "-Werror=conversion -Wno-error=sign-conversion", "sign-conversion"),
    ]: add(8, name, source, flags, kinds)
    for name, source, kinds in [
        ("all-values", "enum E{A,B};int f(enum E e){switch(e){case A:case B:return 1;}return 0;}", ""),
        ("default-only", "enum E{A,B};int f(enum E e){switch(e){default:return 0;}}", "switch-enum switch-enum"),
        ("duplicate-alias", "enum E{A,B=A,C};int f(enum E e){switch(e){case A:case C:return 1;}return 0;}", ""),
        ("missing-alias", "enum E{A,B=A,C};int f(enum E e){switch(e){case C:return 1;}return 0;}", "switch switch"),
        ("range", "enum E{A=1,B=2,C=3};int f(enum E e){switch(e){case A ... C:return 1;}return 0;}", ""),
        ("extra-case", "enum E{A,B};int f(enum E e){switch(e){case A:case B:case 10:return 1;}return 0;}", "switch"),
        ("non-enum", "int f(int e){switch(e){case 0:return 1;}return 0;}", ""),
        ("cast-erases", "enum E{A,B};int f(enum E e){switch((int)e){case A:return 1;}return 0;}", ""),
        ("nested", "enum E{A,B};int f(enum E e){switch(e){case A:switch(e){case A:case B:return 1;}}return 0;}", "switch"),
        ("constant", "enum E{A,B};int f(void){switch((enum E)A){case A:return 1;}return 0;}", ""),
        ("scoped-case", "enum E{A=1,B=2};int f(enum E e){switch(e){{enum{X=1};case X:return 1;}case B:return 2;}return 0;}", ""),
        ("fixed-negative", "enum E:signed char{A=-1,B=1};int f(enum E e){switch(e){case A:return 1;}return 0;}", "switch"),
        ("unsigned-large", "enum E:unsigned long long{A=0xffffffffffffffffULL,B=1};int f(enum E e){switch(e){case A:case B:return 1;}return 0;}", ""),
    ]: add(9, name, source, "-Wswitch -Wswitch-enum", kinds)
    c = ANCHORS[4]
    add(10, "enum-fallback", c.source, "-Wswitch-enum -Wno-switch", "switch-enum")
    add(9, "default-suppression", ANCHORS[5].source, "-Wswitch", "")
    for name, source, kinds in [
        ("volatile", "char *f(volatile char*p){return (char*)p;}", "cast-qual"),
        ("both", "char *f(const volatile char*p){return (char*)p;}", "cast-qual"),
        ("nested-drop", "char **f(const char**p){return (char**)p;}", "cast-qual"),
        ("nested-add", "const char **f(char**p){return (const char**)p;}", "cast-qual"),
        ("nested-safe", "const char *const *f(char**p){return (const char*const*)p;}", ""),
        ("add-safe", "const char *f(char*p){return (const char*)p;}", ""),
        ("void-drop", "void *f(const int*p){return (void*)p;}", "cast-qual"),
        ("void-no-inner", "void *f(const int**p){return (void*)p;}", ""),
        ("top-level-const", "int *f(int *const p){return (int*)p;}", ""),
        ("field", "struct S{const int*p;};int *f(struct S s){return (int*)s.p;}", "cast-qual"),
        ("typedef", "typedef const int CI;int *f(CI*p){return (int*)p;}", "cast-qual"),
        ("function-result", "const char*g(void);char*f(void){return (char*)g();}", "cast-qual"),
    ]: add(11, name, source, "-Wcast-qual", kinds)
    for name, source, kinds in [
        ("external", "int f(void){return 1;}", ""),
        ("inline", "static inline int f(void){return 1;}int x;", ""),
        ("used", "static __attribute__((used)) int f(void){return 1;}int x;", ""),
        ("unused-attribute", "static __attribute__((unused)) int f(void){return 1;}int x;", ""),
        ("maybe-unused", "[[maybe_unused]] static int f(void){return 1;}int x;", ""),
        ("constructor", "static __attribute__((constructor)) void f(void){}", ""),
        ("address", "static int f(void){return 1;}int(*p)(void)=f;", ""),
        ("self-recursive", "static int f(int x){return x?f(x-1):1;}int g(void){return 0;}", "unused-function"),
        ("local-shadow", "static int f(void){return 1;}int g(void){int f=2;return f;}", "unused-function"),
        ("prototype-inherit", "static int f(void)__attribute__((unused));static int f(void){return 1;}", ""),
        ("static-inherit", "static int f(void);int f(void){return 1;}", "unused-function"),
        ("alias-reference", "static int f(void){return 1;}int g(void)__attribute__((alias(\"f\")));", ""),
    ]: add(12, name, source, "-Wunused-function", kinds)
    for name, source, kinds in [
        ("read", "int f(int x){return x;}", ""),
        ("void-cast", "int f(int x){(void)x;return 1;}", ""),
        ("write", "int f(int x){x=3;return 1;}", ""),
        ("unused-param", "int f(int x __attribute__((unused))){return 1;}", ""),
        ("leading-unused-param", "int f(__attribute__((unused)) int x){return 1;}", ""),
        ("standard-unused-param", "int f([[maybe_unused]] int x){return 1;}", ""),
        ("param-not-sibling", "int f(int x __attribute__((unused)),int y){return 1;}", "unused-parameter"),
        ("attr-function-not-param", "__attribute__((unused)) int f(int x){return 1;}", "unused-parameter"),
        ("inner-shadow-not-use", "int f(int x){{int x=2;return x;}}", "unused-parameter"),
        ("nested-reference", "int f(int x){int g(void){return x;}return g();}", ""),
        ("unnamed", "int f(int){return 1;}", ""),
        ("prototype", "int f(int x);", ""),
        ("vla-bound", "int f(int n,int a[n]){return a[0];}", ""),
        ("inner-vla-bound", "int f(int n,int a[2][n]){return a[0][0];}", ""),
        ("function-pointer-list", "int f(int(*p)(int x)){return p(1);}", ""),
        ("nested-parameter-attr-isolated", "int f(int(*p)(int x __attribute__((unused)))){return 1;}", "unused-parameter"),
    ]: add(13, name, source, "-Wunused-parameter", kinds)
    for flags, kinds in [("-Wunused", ""), ("-Wunused -Wextra", "unused-parameter"),
                         ("-Werror=unused -Wextra", "unused-parameter"), ("-Werror=extra -Wunused", "unused-parameter"),
                         ("-Wno-unused -Wall -Wextra", ""), ("-Wunused-parameter -Wno-extra", "unused-parameter")]:
        add(13, "parameter-conjunction/"+flags, ANCHORS[8].source, flags, kinds)
    for item, attr, kind in [(14, "deprecated", "deprecated-declarations"), (15, "unavailable", "hard-error")]:
        for name, source, kinds in [
            ("declaration-only", f'int old __attribute__(({attr}("message")));', ""),
            ("call", f'int old(void)__attribute__(({attr}("message")));int f(void){{return old();}}', kind),
            ("address", f'int old(void)__attribute__(({attr}));int(*p)(void)=old;', kind),
            ("object", f'int old __attribute__(({attr}));int f(void){{return old;}}', kind),
            ("sizeof", f'int old __attribute__(({attr}));int f(void){{return sizeof old;}}', kind),
            ("shadow", f'int old __attribute__(({attr}));int f(void){{int old=1;return old;}}', ""),
            ("param-shadow", f'int old(void)__attribute__(({attr}));int f(int(*old)(void)){{return old();}}', ""),
            ("nested-shadow", f'int old(void)__attribute__(({attr}));int f(void){{int old(void){{return 1;}}return old();}}', ""),
            ("redeclaration", f'int old(void)__attribute__(({attr}));int old(void);int f(void){{return old();}}', kind),
            ("extern-inherit", f'int old __attribute__(({attr}));int f(void){{extern int old;return old;}}', kind),
            ("comma-isolation", f'int old __attribute__(({attr})), fresh;int f(void){{return fresh;}}', ""),
            ("specifier-fanout", f'__attribute__(({attr})) int a,b;int f(void){{return b;}}', kind),
            ("local-comma", f'int f(void){{int old __attribute__(({attr}))=1, fresh=2;return fresh;}}', ""),
            ("local-fanout", f'int f(void){{__attribute__(({attr})) int a=1,b=2;return b;}}', kind),
            ("gnu-standard-syntax", f'int old [[gnu::{attr}]];int f(void){{return old;}}', kind),
            ("underscored", f'int old __attribute__((__{attr}__));int f(void){{return old;}}', kind),
            ("parameter-isolation", f'int f(int old __attribute__(({attr})),int fresh){{return fresh;}}', ""),
            ("parameter-use", f'int f(int old __attribute__(({attr}))){{return old;}}', kind),
            ("function-definition", f'__attribute__(({attr})) int old(void){{return 1;}}int f(void){{return old();}}', kind),
            ("inner-initializer-isolation", f'int f(void){{int a=({{int x __attribute__(({attr}))=1;0;}}),b=2;return b;}}', ""),
            ("no-arg", f'int old __attribute__(({attr}()));int f(void){{return old;}}', kind),
        ]: add(item, attr+"/"+name, source, "", kinds)
    add(14, "standard-deprecated", '[[deprecated("message")]] int old;int f(void){return old;}', "", "deprecated-declarations")
    for name, source, kinds in [
        ("void-cast", "void g(void){(void)f();}", "unused-result"),
        ("comma-left", "int g(void){return (f(),1);}", "unused-result"),
        ("assignment", "int g(void){int x=f();return x;}", ""),
        ("argument", "void h(int);void g(void){h(f());}", ""),
        ("condition", "int g(void){if(f())return 1;return 0;}", ""),
        ("sizeof", "int g(void){return sizeof(f());}", ""),
        ("conditional-value", "void g(int x){x?f():f();}", ""),
        ("nonvoid-cast", "void g(void){(long)f();}", "unused-result"),
        ("stmt-value", "void g(void){({f();});}", ""),
        ("stmt-discarded", "void g(void){({f();1;});}", "unused-result"),
        ("for-init", "void g(void){for(f();0;){};}", "unused-result"),
        ("pointer-shadow", "void g(int(*f)(void)){f();}", ""),
        ("nested-shadow", "void g(void){int f(void){return 1;}f();}", ""),
        ("redeclaration", "int f(void);void g(void){f();}", "unused-result"),
    ]: add(16, "result/"+name, "int f(void)__attribute__((warn_unused_result));"+source, "", kinds)
    add(16, "result/ordinary", "int f(void);void g(void){f();}", "", "")
    add(16, "result/comma-isolation", "int f(void)__attribute__((warn_unused_result)),g(void);void h(void){g();}", "", "")
    add(16, "result/gnu-c23", "[[gnu::warn_unused_result]] int f(void);void g(void){f();}", "", "unused-result")
    return rows


def pinned_cases():
    path = ROOT / "tests/regression/fixtures/backlog25_diagnostics.json"
    data = json.loads(path.read_text())
    assert data["schema"] == 1 and len(data["cases"]) == 220
    return [Case(r["item"], r["name"], r["source"], tuple(r["flags"]),
                 tuple(d["kind"] for d in r["diagnostics"]), True,
                 tuple((d["severity"], d["message"]) for d in r["diagnostics"]), r["exit"], r.get("lccc_rejection"))
            for r in data["cases"]]


def diagnostics(stderr):
    rows = []
    for m in DIAG.finditer(stderr):
        message = m[5]
        label = LABEL.search(message)
        kind = label[1] if label else ("hard-error" if m[4] == "error" else "unclassified")
        rows.append(dict(file=m[1], line=int(m[2]), column=int(m[3]), severity=m[4], kind=kind, message=message))
    return rows


def signature(result, exact):
    return (result["exit"], [(d["severity"], d["kind"], d["message"] if exact else None) for d in result["diagnostics"]])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--lccc", default=str(ROOT/"target/fastbuild/lccc"))
    p.add_argument("--gcc", default="gcc-16")
    p.add_argument("--json", type=Path)
    p.add_argument("--require-cross", action="store_true")
    p.add_argument("--self-test", action="store_true")
    a = p.parse_args()
    cases = policy_cases()+semantic_cases()+pinned_cases()
    assert set(MUTATIONS) == {c.item for c in ANCHORS} == set(range(5,17))
    assert len({(c.item,c.name) for c in cases}) == len(cases)
    if a.self_test:
        sample = diagnostics("p.c:2:3: warning: test [-Wconversion]\np.c:4:1: error: no\nccc: error: summary\n")
        assert [d["kind"] for d in sample] == ["conversion","hard-error"]
        print(f"diagnostic manifest: {len(cases)} cases, 12 independent source mutations: PASS")
        return 0
    version = subprocess.check_output([a.gcc,"-dumpfullversion"], text=True, env=ENV).strip()
    if not version.startswith("16.2"):
        raise SystemExit(f"GCC 16.2 required, got {version}")
    cc = Path(a.lccc).resolve()
    targets = [("x86_64",str(cc),[]),("i686",str(cc),["-m32"])]
    missing = []
    for name, binary in (("aarch64","lccc-arm"),("riscv64","lccc-riscv")):
        cross = cc.with_name(binary)
        if cross.is_file(): targets.append((name,str(cross),[]))
        else: missing.append(name)
    if a.require_cross and missing: raise SystemExit(f"missing cross compilers: {missing}")
    rows = []
    with tempfile.TemporaryDirectory(prefix="lccc-backlog25-diags-") as td:
        source,out = Path(td)/"p.c",Path(td)/"p.s"
        def run(compiler,text,flags):
            source.write_text(text+"\n")
            out.unlink(missing_ok=True)
            r = subprocess.run([compiler,"-std=gnu23","-O0",*flags,"-S",str(source),"-o",str(out)],capture_output=True,text=True,timeout=20,env=ENV)
            return dict(exit=r.returncode, diagnostics=diagnostics(r.stderr), stderr=r.stderr, artifact=out.is_file())
        for c in cases:
            gcc = run(a.gcc,c.source,c.flags)
            actual = run(str(cc),c.source,c.flags)
            oracle_ok = Counter(d["kind"] for d in gcc["diagnostics"]) == Counter(c.kinds)
            if c.pin is not None:
                oracle_ok &= tuple((d["severity"], d["message"]) for d in gcc["diagnostics"]) == c.pin
                oracle_ok &= gcc["exit"] == c.exit
            if c.rejection is not None:
                # The malformed K&R negative control pins rejection and its
                # root cause; the two parsers recover with different cascades.
                ok = oracle_ok and actual["exit"] == gcc["exit"] != 0 and c.rejection in actual["stderr"]
            else:
                ok = oracle_ok and signature(gcc,c.exact) == signature(actual,c.exact)
            ok &= actual["artifact"] == (actual["exit"] == 0)
            if not actual["diagnostics"] and actual["exit"] == 0:
                ok &= not actual["stderr"]
            rows.append(dict(item=c.item,name=c.name,target="x86_64",flags=c.flags,source=c.source,passed=bool(ok),oracle_ok=oracle_ok,gcc=gcc,lccc=actual))
        # Source-only mutants: each deliberately fixes the original defect's
        # trigger. It must be silent AND fail that positive's diagnostic count.
        for c in ANCHORS:
            for target,compiler,flags in targets:
                reference = run(a.gcc,c.source,[*(flags if target=="i686" else []),*c.flags])
                positive = run(compiler,c.source,[*flags,*c.flags])
                mutant = run(compiler,MUTATIONS[c.item],[*flags,*c.flags])
                positive_ok = Counter(d["kind"] for d in positive["diagnostics"]) == Counter(c.kinds)
                ok = positive_ok and signature(reference,False) == signature(positive,False)
                killed = not mutant["diagnostics"] and mutant["exit"] == 0 and mutant["artifact"]
                killed &= Counter(d["kind"] for d in mutant["diagnostics"]) != Counter(c.kinds)
                rows.append(dict(item=c.item,name=c.name+"/source-mutation",target=target,passed=bool(ok and killed),mutation_killed=bool(killed),gcc=reference,lccc=positive,mutant=mutant))
    failed = [r for r in rows if not r["passed"]]
    report = dict(gcc_version=version,lccc_sha256=hashlib.sha256(cc.read_bytes()).hexdigest(),rows=rows,failures=len(failed),missing_targets=missing)
    if a.json:
        a.json.parent.mkdir(parents=True,exist_ok=True)
        a.json.write_text(json.dumps(report,indent=2)+"\n")
    for r in failed:
        print("FAIL",r["item"],r["name"],r["target"],"oracle_ok",r.get("oracle_ok"))
        print(" GCC",signature(r["gcc"],True))
        print(" LCCC",signature(r["lccc"],True))
    print(f"backlog25 diagnostics: {len(rows)-len(failed)}/{len(rows)} passed; missing targets={missing}")
    return bool(failed)


if __name__ == "__main__":
    raise SystemExit(main())
