#!/usr/bin/env python3
"""Live GCC 16.2 source-warning differential, policy and silent-control gate.

Real -S compilation checks rc and primary text/severity/option labels. Repeated
GCC diagnostics at the identical source location (frontend + optimized pass)
are counted once; distinct source occurrences are never collapsed. Caret checks
are separate: this gate does not claim universal diagnostic-layout identity.
"""
from __future__ import annotations
import argparse
from dataclasses import dataclass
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

@dataclass(frozen=True)
class Case:
    item: int
    name: str
    source: str
    flags: tuple[str, ...]
    positive: bool = False
    rejection_only: bool = False

ANCHORS = [
    Case(1,"unused-label","int f(void){orphan:return 0;}",("-Wunused-label",),True),
    Case(2,"unused-but-set-parameter","void f(int x){x=3;}",("-Wunused-but-set-parameter",),True),
    Case(3,"unused-local-typedefs","void f(void){typedef int Alias;}",("-Wunused-local-typedefs",),True),
    Case(4,"empty-body","void f(int x){if(x);}",("-Wempty-body",),True),
    Case(5,"dangling-else","int f(int x,int y){if(x)if(y)return 1;else return 2;return 0;}",("-Wdangling-else",),True),
    Case(6,"logical-op","int f(int x){return x&&x;}",("-Wlogical-op",),True),
    Case(7,"logical-not-parentheses","int f(int x,int y){return !x==y;}",("-Wlogical-not-parentheses",),True),
    Case(8,"bool-compare","int f(_Bool x){return x==2;}",("-Wbool-compare",),True),
    Case(9,"bool-operation","int f(_Bool x){return ~x;}",("-Wbool-operation",),True),
    Case(10,"int-in-bool-context","int f(int x,int y){if(x*y)return 1;return 0;}",("-Wint-in-bool-context",),True),
    Case(11,"address","int f(void);int g(void){return f!=0;}",("-Waddress",),True),
    Case(12,"array-compare","int a[3],b[3];int f(void){return a==b;}",("-Warray-compare",),True),
    Case(13,"tautological-compare","int f(int x){return x==x;}",("-Wtautological-compare",),True),
    Case(14,"duplicated-cond","int f(int x){if(x==3)return 1;else if(x==3)return 2;return 0;}",("-Wduplicated-cond",),True),
    Case(15,"duplicated-branches","int f(int x,int y){if(x)return y;else return y;}",("-Wduplicated-branches",),True),
    Case(16,"shift-negative-value","int f(void){return -1<<3;}",("-Wshift-negative-value",),True),
    Case(16,"shift-overflow","int f(void){return 1073741824<<2;}",("-Wshift-overflow=2",),True),
    Case(16,"shift-count-negative","int f(int x){return x<<-1;}",("-Wshift-count-negative",),True),
    Case(16,"shift-count-overflow","int f(int x){return x<<32;}",("-Wshift-count-overflow",),True),
    Case(17,"pointer-arith","void *f(void *p){return p+1;}",("-Wpointer-arith",),True),
    Case(18,"nested-externs","void f(void){extern int x;(void)x;}",("-Wnested-externs",),True),
    Case(19,"float-equal","int f(double x,double y){return x==y;}",("-Wfloat-equal",),True),
]

# Independent source controls and adversarial boundaries. The live oracle runs
# on every row; none of its expectations is derived from the candidate binary.
def semantics():
    out=[]
    def add(item,flag,name,source,extra=()):out.append(Case(item,name,source,(f"-W{flag}",*extra)))
    for name,source in [
        ("label-direct","int f(void){goto used;used:return 0;}"),
        ("label-computed","void *f(void){return &&used;used:return 0;}"),
        ("label-asm",'void f(void){asm goto(""::::used);used:;}'),
        ("label-unused-attribute","void f(void){label: __attribute__((unused));}"),
        ("label-local-namespace","int f(void){goto used;{__label__ local;used:return 0;local:return 1;}}"),
        ("label-shadow","void f(void){__label__ l;goto l;{__label__ l;l:;}l:;}"),
    ]:add(1,"unused-label",name,source)
    # Parser rejection stops sema in lccc; GCC's later unused-label recovery
    # warning is not a parser contract. Pin nonzero status AND the primary error.
    out.append(Case(1,"label-asm-missing-template","void f(void){asm goto(::::used);used:;}",("-Wunused-label",),rejection_only=True))
    for level in range(4):
        for name,body in [("assigned","x=3;"),("increment","x++;"),("compound","x+=2;"),("read","x=3;(void)x;"),("sizeof","x=3;(void)sizeof(x);")]:
            add(2,f"unused-but-set-parameter={level}",f"parameter/{level}/{name}",f"void f(int x){{{body}}}")
    for name,source in [
        ("typedef-used","void f(void){typedef int A;A x;(void)x;}"),
        ("typedef-sizeof","void f(void){typedef int A;(void)sizeof(A);}"),
        ("typedef-shadow","void f(void){typedef int A;{typedef char A;A x;(void)x;}}"),
        ("typedef-shadow-unused","void f(void){typedef int A;{typedef int A;}}"),
        ("typedef-other","void f(void){typedef int A;{typedef int B;B x;(void)x;}}"),
        ("typedef-redecl","void f(void){typedef int A;typedef int A;}"),
        ("typedef-object-shadow","void f(void){typedef int A;{int A;A=0;}}"),
        ("typedef-unused-attribute","void f(void){typedef int A __attribute__((unused));}"),
        ("typedef-global","typedef int A;"),
        ("typedef-cast","void f(void){typedef int A;(void)(A)1;}"),
    ]:add(3,"unused-local-typedefs",name,source)
    for name,source in [
        ("braces","void f(int x){if(x){}}"),
        ("if-else-empty","void f(int x){if(x);else;}"),
        ("else-empty","void f(int x){if(x){}else;}"),
        ("do-empty","void f(int x){do;while(x);}"),
        ("while-empty","void f(int x){while(x);}"),
        ("for-empty","void f(int x){for(;x;);} "),
    ]:add(4,"empty-body",name,source)
    for name,source in [
        ("braced-then","int f(int x,int y){if(x){if(y)return 1;else return 2;}return 0;}"),
        ("two-elses","int f(int x,int y){if(x)if(y)return 1;else return 2;else return 3;}"),
        ("loop-else","int f(int x,int y){if(x)while(y)if(x)return 1;else return 2;return 0;}"),
    ]:add(5,"dangling-else",name,source)
    for name,source in [
        ("logical-or","int f(int x){return x||x;}"),
        ("logical-mask","int f(int x){return x&&8;}"),
        ("logical-bool-mask","int f(_Bool x){return x&&8;}"),
        ("logical-reversed-mask","int f(int x){return 8&&x;}"),
        ("logical-one","int f(int x){return x&&1;}"),
        ("logical-chain-bool-and","int f(int x,int y){return (x&&y)&&8;}"),
        ("logical-chain-bool-or","int f(int x,int y){return (x||y)||8;}"),
        ("logical-calls","int g(void);int f(void){return g()&&g();}"),
        ("logical-volatile","volatile int x;int f(void){return x&&x;}"),
        ("logical-range","int f(int x){return x>2&&x<1;}"),
        ("logical-exhaustive","int f(int x){return x<1||x>0;}"),
        ("logical-range-safe","int f(int x){return x>2&&x<9;}"),
        ("logical-macro","#define CHECK(x) ((x)&&(x))\nint f(int x){return CHECK(x);}"),
    ]:add(6,"logical-op",name,source)
    for name,source in [
        ("not-parens","int f(int x,int y){return (!x)==y;}"),
        ("not-multi-parens","int f(int x,int y){return (((!x)))==y;}"),
        ("not-zero","int f(int x){return !x==0;}"),
        ("not-one","int f(int x){return !x==1;}"),
        ("not-bool","int f(int x,_Bool y){return !x==y;}"),
        ("not-bool-expr","int f(int x,int y){return !x==(y>3);}"),
        ("not-bool-bitwise","int f(int x,_Bool y,_Bool z){return !x==~(y|z);}"),
    ]:add(7,"logical-not-parentheses",name,source)
    for op in ["==","!=","<","<=",">",">="]:
        for value in [-1,0,1,2]:
            add(8,"bool-compare",f"bool/{op}/{value}",f"int f(_Bool x){{return x{op}{value};}}")
            add(8,"bool-compare",f"bool-reverse/{op}/{value}",f"int f(_Bool x){{return {value}{op}x;}}")
    for name,source in [
        ("bool-not-int","int f(int x){return ~x;}"),
        ("bool-comparison-not","int f(int x){return ~(x>0);}"),
        ("bool-increment","int f(_Bool x){return ++x;}"),
        ("bool-decrement","int f(_Bool x){return x--;}"),
        ("bool-logical-not","int f(_Bool x){return !x;}"),
    ]:add(9,"bool-operation",name,source)
    for name,source in [
        ("condition-product-one","int f(int x){return x*1?1:0;}"),
        ("condition-product-zero","int f(int x){return x*0?1:0;}"),
        ("condition-product-constant","int f(void){return 2*3?1:0;}"),
        ("condition-shift","int f(int x){return x<<1?1:0;}"),
        ("condition-shift-one","int f(int x){return 1<<x?1:0;}"),
        ("condition-plus","int f(int x,int y){return x+y?1:0;}"),
        ("condition-ternary","int f(int x){return (x?3:4)?1:0;}"),
        ("condition-normalized","int f(int x){return (x?1:0)?1:0;}"),
        ("condition-not-product","int f(int x,int y){return !(x*y);}"),
        ("condition-float-product","int f(double x,double y){return x*y?1:0;}"),
    ]:add(10,"int-in-bool-context",name,source)
    for name,source in [
        ("address-weak","int g(void)__attribute__((weak));int f(void){return g!=0;}"),
        ("address-if","int g(void);int f(void){if(g)return 1;return 0;}"),
        ("address-negated","int g(void);int f(void){return !g;}"),
        ("address-object","int x;int f(void){return &x==0;}"),
        ("address-pointer","int f(int *p){return p!=0;}"),
        ("address-explicit-cast","int x;int f(void){return (void*)&x==0;}"),
        ("address-member","struct S{int x;};int f(struct S *p){return &p->x!=0;}"),
    ]:add(11,"address",name,source)
    for name,source in [
        ("array-explicit","int a[3],b[3];int f(void){return &a[0]==&b[0];}"),
        ("array-pointer","int a[3];int f(int *p){return a==p;}"),
        ("array-relational","int a[3],b[3];int f(void){return a<b;}"),
    ]:add(12,"array-compare",name,source)
    for name,source in [
        ("self-not-equal","int f(int x){return x!=x;}"),
        ("self-fp","int f(double x){return x==x;}"),
        ("self-volatile","int f(volatile int x){return x==x;}"),
        ("self-call","int g(void);int f(void){return g()==g();}"),
        ("self-cast","int f(int x){return x==(long)x;}"),
        ("self-subscript","int f(int *p){return p[0]==p[0];}"),
        ("self-arithmetic","int f(int x){return (x+1)==(x+1);}"),
        ("self-macro","#define SELF(x) ((x)==(x))\nint f(int x){return SELF(x);}"),
    ]:add(13,"tautological-compare",name,source)
    for name,source in [
        ("chain-different","int f(int x){if(x==1)return 1;else if(x==2)return 2;return 0;}"),
        ("chain-call","int g(void);int f(void){if(g())return 1;else if(g())return 2;return 0;}"),
        ("chain-three","int f(int x){if(x==1)return 1;else if(x==2)return 2;else if(x==1)return 3;return 0;}"),
        ("chain-volatile","int f(volatile int x){if(x)return 1;else if(x)return 2;return 0;}"),
        ("chain-siblings","int f(int x){if(x==1)return 1;if(x==1)return 2;return 0;}"),
    ]:add(14,"duplicated-cond",name,source)
    for name,source in [
        ("branches-different","int f(int x){if(x)return 1;else return 2;}"),
        ("branches-ternary","int f(int x,int y){return x?y:y;}"),
        ("branches-call","void g(void);void f(int x){if(x)g();else g();}"),
        ("branches-block","int f(int x,int y){if(x){y++;return y;}else{y++;return y;}}"),
    ]:add(15,"duplicated-branches",name,source)
    for name,source,flags in [
        ("shift-signed-signbit","int f(void){return 1<<31;}",()),
        ("shift-signed-signbit-level1","int f(void){return 1<<31;}",("-Wshift-overflow=1",)),
        ("shift-unsigned","unsigned f(void){return 0x80000000u<<1;}",()),
        ("shift-wrapped","int f(void){return 0x40000000<<2;}",("-fwrapv",)),
        ("shift-negative-wrapped","int f(void){return -1<<1;}",("-fwrapv",)),
        ("shift-signed-char","int f(signed char x){return x<<8;}",()),
        ("shift-right-negative","int f(int x){return x>>-1;}",()),
        ("shift-right-wide","int f(int x){return x>>32;}",()),
        ("shift-dead","int f(void){return 0&&(1<<64);}",()),
        ("shift-sizeof","int f(void){return sizeof(1<<64);}",()),
        ("shift-unevaluated-branch","int f(void){return 1?0:(1<<64);}",()),
        ("shift-conditional-branch","int f(int x){return x?0:(1<<64);}",()),
        ("shift-vector","typedef int V __attribute__((vector_size(16)));V f(V x){return x<<32;}",()),
    ]:add(16,"shift-overflow=2",name,source,flags)
    for name,source in [
        ("pointer-ordinary","char *f(char *p){return p+1;}"),
        ("pointer-increment","void *f(void *p){return ++p;}"),
        ("pointer-compound","void *f(void *p){p+=2;return p;}"),
        ("pointer-function","void g(void);void *f(void){return g+1;}"),
        ("pointer-subtract","long f(void *a,void *b){return a-b;}"),
    ]:add(17,"pointer-arith",name,source)
    for name,source in [
        ("extern-function","void f(void){int g(void);g();}"),
        ("extern-file-redecl","int x;void f(void){extern int x;(void)x;}"),
        ("extern-static","void f(void){static int x;(void)x;}"),
        ("extern-global","extern int x;"),
    ]:add(18,"nested-externs",name,source)
    for name,source in [
        ("float-self","int f(double x){return x==x;}"),
        ("float-exact","int f(double x){return x==0.0;}"),
        ("float-int","int f(int x){return x==0;}"),
        ("float-ordered","int f(double x,double y){return x<y;}"),
    ]:add(19,"float-equal",name,source)
    return out


def folded_boolean_contexts():
    """Value identities must not erase GCC's source-level boolean warning."""
    expressions = ('x*0', '0*x', 'x?3:3', 'x?0:0', 'x?1:1',
                   '1?x*0:3', '0?x*0:3', '0*x?3:4', '(x?0:0)*3',
                   '__builtin_constant_p(x)*0', '__builtin_constant_p(x)?3:3',
                   '__builtin_constant_p(1)*0', '(int)0.0*x', '2*3',
                   '1?3:4', 'sizeof(x)*0')
    return [Case(10, f'source-bool/{expression}/{opt}/{policy}',
                 f'int f(int x){{return ({expression}) ? 1 : 0;}}',
                 (opt, policy))
            for expression in expressions for opt in ('-O0', '-O2')
            for policy in ('-Wint-in-bool-context', '-Werror=int-in-bool-context')]


def nested_diagnostic_queries():
    """A query's value proof must not inherit its enclosing source-warning mode."""
    probes = {
        'shadowed-parameter': 'extern int x; int f(int x){return (__builtin_constant_p(x)*0)?1:0;}',
        'shadowed-local': 'extern int x; int f(void){int x=7; return (__builtin_constant_p(x)*0)?1:0;}',
        'zero-conversion': 'unsigned char f(int x){return x*0;}',
        'equal-conversion': 'unsigned char f(int x){return x?3:3;}',
        'invariant-shift': 'unsigned f(int x){return 1u << (x*0+32);}',
        'zero-overflow': 'unsigned char f(int x){return __builtin_constant_p(x*0)?256:0;}',
        'equal-overflow': 'unsigned char f(int x){return __builtin_constant_p(x?3:3)?256:0;}',
        'zero-shift': 'unsigned f(int x){return 1u<<(__builtin_constant_p(x*0)?32:0);}',
        'equal-bool': 'int f(int x){return (__builtin_constant_p(x?3:3)?3:0)?1:0;}',
        'nested-bool': 'int f(int x){return (__builtin_constant_p(__builtin_constant_p(x))*0)?1:0;}',
        'effect-bool': 'int f(int x){return (__builtin_constant_p(x++)*0)?1:0;}',
        'call-bool': 'int h(void); int f(void){return (__builtin_constant_p(h())*0)?1:0;}',
        'pure-call': '__attribute__((pure)) int h(int); int f(int x){return (__builtin_constant_p(h(x))*0)?1:0;}',
        'const-call': '__attribute__((const)) int h(int); int f(int x){return (__builtin_constant_p(h(x))*0)?1:0;}',
        'volatile-bool': 'int f(volatile int x){return (__builtin_constant_p(x)*0)?1:0;}',
        'atomic-bool': 'int f(_Atomic int x){return (__builtin_constant_p(x)*0)?1:0;}',
        'local-object': 'unsigned char f(void){const int c=3;return __builtin_constant_p(c)?256:0;}',
        'static-object': 'static const int c=3; unsigned char f(void){return __builtin_constant_p(c)?256:0;}',
        'file-initializer': 'static const int c=3; unsigned char n=__builtin_constant_p(c)?256:0;',
        'local-static-initializer': 'void f(void){static const int c=3; static unsigned char n=__builtin_constant_p(c)?256:0;}',
        'global-local-initializer': 'static const int c=3; int f(void){static unsigned char n=__builtin_constant_p(c)?256:0;return n;}',
        'intrinsic-conversion': 'int f(int x){return (__builtin_constant_p(__builtin_popcount(x))*0)?1:0;}',
        'invalid-query-shift': 'int f(int x){return (__builtin_constant_p(x)<<32)?1:0;}',
        'invalid-literal-shift': 'int f(void){return (1<<32)?1:0;}',
        'dead-arm-multiply': 'int f(int x){return ((0?x:1)*0)?1:0;}',
        'overflow-multiply': 'int f(void){return (2147483647*2)?1:0;}',
        'overflow-add': 'int f(void){return 2147483647+1;}',
        'overflow-sub': 'int f(void){return (-2147483647-1)-1;}',
        'dead-overflow': 'int f(void){return 0?(2147483647*2):1;}',
        'unsigned-wrap': 'unsigned f(void){return 4294967295u*2u;}',
        'non-overflow': 'int f(void){return 1073741823*2;}',
        'floating-multiply': 'int f(void){return (1.0*2.0)?1:0;}',
    }
    return [Case(10, f'query-source/{name}/{opt}/{error}', source,
                 (opt, '-Wconversion', '-Wint-in-bool-context', *error))
            for name, source in probes.items() for opt in ('-O0', '-O2')
            for error in ((), ('-Werror',))]


def range_boundaries():
    """Live-oracle signedness/LP64/ILP32 matrix, including silent controls.

    These are diagnostic precision tests, not a claim of universal GCC range
    folding equivalence. Every row executes on all four supported backends.
    """
    types = ('int', 'unsigned int', 'long', 'unsigned long', 'long long',
             'unsigned long long', 'signed char', 'unsigned char', '_Bool')
    endpoints = (
        ('<', '1U', '>', '-1'), ('<', '0U', '>=', '0'),
        ('<', '1U', '<', '-1'), ('>', '-1U', '<', '0'),
        ('>=', '2147483648U', '<', '0'), ('<', '2147483648U', '>=', '0'),
        ('==', '-1U', '==', '-1'), ('<', '1UL', '>', '-1L'),
        ('<', '1ULL', '>', '-1LL'), ('<', '0xffffffffU', '==', '-1'),
        ('>=', '0UL', '<', '0'), ('<', '3', '<=', '2'),
        ('>', '2U', '<', '1'), ('<', '3U', '>=', '3'),
    )
    rows = []
    for ty in types:
        for index, (a, n, b, m) in enumerate(endpoints):
            for logical in ('&&', '||'):
                rows.append(Case(6, f'converted-range/{ty}/{index}/{logical}',
                                 f'int f({ty} x){{return x {a} {n} {logical} x {b} {m};}}',
                                 ('-Wlogical-op',)))
    for ty in ('signed', 'unsigned'):
        for width in (1, 7, 31, 32):
            for logical in ('&&', '||'):
                for comparison in ('< -1', '> -1'):
                    rows.append(Case(6, f'converted-range/bitfield/{ty}/{width}/{logical}/{comparison}',
                                     f'struct S{{{ty} x:{width};}}; '
                                     f'int f(struct S s){{return s.x < 1U {logical} s.x {comparison};}}',
                                     ('-Wlogical-op',)))
    return rows


def boolean_boundaries():
    """Typed scalar constants and non-scalar masks are different domains.

    The 64-bit rows and vector controls run on all four drivers. The explicit
    __int128 rows are host-only: GCC's i686 target does not support that type.
    Zero/one, ordinary integer and floating operands remain silent controls.
    """
    rows = []
    forms = (('_Bool x', 'x'), ('int x', '(x != 0)'), ('int x', '!x'))
    constants = ('0', '1', '2', '-1', '~0U', '~0UL', '~0ULL',
                 '0x8000000000000000ULL', '0xffffffffU', '-1ULL',
                 '(unsigned char)-1', '(signed char)-1',
                 '(unsigned long long)-2', '(long long)0x8000000000000000ULL')
    wide = ('(unsigned __int128)-1', '(unsigned __int128)1 << 127',
            '-((__int128)1 << 126) - ((__int128)1 << 126)',
            '(((__int128)1 << 126) - 1) * 2 + 1',
            '(__int128)0xffffffffffffffffULL')
    ops = ('==', '!=', '<', '<=', '>', '>=')
    for prefix, values in (('converted-bool', constants), ('wide-bool', wide)):
        for form, (parameter, expression) in enumerate(forms):
            for index, constant in enumerate(values):
                for op in ops:
                    for reverse in (False, True):
                        left, right = (f'({constant})', expression) if reverse else (expression, f'({constant})')
                        rows.append(Case(8, f'{prefix}/{form}/{index}/{op}/{reverse}',
                                         f'int f({parameter}){{return {left} {op} {right};}}',
                                         ('-Wbool-compare',)))
    for op in ops:
        for reverse in (False, True):
            left, right = ('2', '(*x == *y)') if reverse else ('(*x == *y)', '2')
            rows.append(Case(8, f'bool-vector/compare/{op}/{reverse}',
                             'typedef int V __attribute__((vector_size(16))); '
                             f'void f(V *out,V *x,V *y){{*out = {left} {op} {right};}}',
                             ('-Wbool-compare',)))
        rows.append(Case(9, f'bool-vector/not/{op}',
                         'typedef int V __attribute__((vector_size(16))); '
                         f'void f(V *out,V *x,V *y){{*out = ~(*x {op} *y);}}',
                         ('-Wbool-operation',)))
    for parameter, expression in (('int x', 'x'), ('_Bool x', 'x')):
        for value in ('1.0', '1e20', '(void *)0'):
            # Pointer operands use a separate constraint diagnostic; there is
            # no scalar boolean-constant warning to invent alongside it.
            rows.append(Case(8, f'converted-bool/control/{parameter}/{value}',
                             f'int f({parameter}){{return {expression} == {value};}}',
                             ('-Wbool-compare',)))
    return rows


def policy():
    rows=[]
    for case in ANCHORS:
        leaf=case.name
        for flags in [(),("-Wall",),("-Wextra",),("-Wall","-Wextra"),
                      (f"-Wno-{leaf}","-Wall","-Wextra"),
                      (f"-Werror={leaf}",), (f"-W{leaf}","-Werror",f"-Wno-error={leaf}"),
                      ("-w",f"-Werror={leaf}"), (f"-Wno-error={leaf}",)]:
            rows.append(Case(case.item,case.name+"/policy/"+" ".join(flags),case.source,flags))
        rows.append(Case(case.item,case.name+"/pragma-ignore",f'#pragma GCC diagnostic ignored "-W{leaf}"\n'+case.source,(f"-Werror={leaf}",)))
        rows.append(Case(case.item,case.name+"/pragma-enable",f'#pragma GCC diagnostic warning "-W{leaf}"\n'+case.source,(f"-Wno-{leaf}",)))
    return rows


def signature(stderr):
    seen=set();rows=[]
    for _,line,col,severity,text in DIAG.findall(stderr):
        key=(line,col,severity,text)
        if key not in seen:
            rows.append((severity,text));seen.add(key)
    return rows


def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc',default='target/fastbuild/lccc')
    ap.add_argument('--gcc',default='gcc-16')
    ap.add_argument('--require-cross',action='store_true')
    ap.add_argument('--json')
    ap.add_argument('--items',help='comma-separated item numbers for focused development')
    ns=ap.parse_args()
    version=subprocess.check_output([ns.gcc,'-dumpfullversion'],text=True).strip()
    if version!='16.2.0':raise SystemExit('requires GCC 16.2.0, not '+version)
    selected=set(map(int,ns.items.split(','))) if ns.items else None
    cases=[c for c in ANCHORS+semantics()+folded_boolean_contexts()+nested_diagnostic_queries()+range_boundaries()+boolean_boundaries()+policy() if selected is None or c.item in selected]
    lccc=str(Path(ns.lccc).resolve())
    targets=[('x86_64',lccc,[])]
    for name,filename,flags in [('i686','lccc-i686',[]),('aarch64','lccc-arm',[]),('riscv64','lccc-riscv',[])]:
        candidate=Path(lccc).with_name(filename)
        if candidate.is_file():targets.append((name,str(candidate),flags))
        elif ns.require_cross:raise SystemExit('missing target '+name)
    rows=[]
    with tempfile.TemporaryDirectory(prefix='lccc-backlog50-expression-') as td:
        p=Path(td)/'probe.c'
        def run(compiler,source,flags,arch):
            p.write_text(source+'\n')
            oracle_flags=['-m32'] if arch=='i686' and compiler==ns.gcc else []
            cmd=[compiler,'-std=gnu17','-O1','-fdiagnostics-color=never',*oracle_flags,*flags,'-S',str(p),'-o',str(Path(td)/'probe.s')]
            r=subprocess.run(cmd,env=ENV,capture_output=True,text=True,timeout=40)
            return r.returncode,signature(r.stderr),r.stderr
        for case in cases:
            for arch,compiler,flags in targets if case in ANCHORS or case.name.startswith(("converted-range/", "converted-bool/", "bool-vector/", "source-bool/", "query-source/")) else targets[:1]:
                gcc=run(ns.gcc,case.source,case.flags,arch)
                got=run(compiler,case.source,(*flags,*case.flags),arch)
                ok=gcc[:2]==got[:2] and (not case.positive or bool(gcc[1]))
                if case.rejection_only:
                    errors=lambda result:[row for row in result[1] if row[0]=='error']
                    ok=gcc[0]!=0 and got[0]!=0 and errors(gcc)==errors(got) and bool(errors(gcc))
                ok=ok and 'tolerated but not implemented' not in got[2]
                row={'item':case.item,'name':case.name,'target':arch,'pass':ok,'gcc':gcc,'lccc':got}
                rows.append(row)
                if not ok:print(f'FAIL {case.item} {case.name}/{arch}\n  GCC {gcc[:2]}\n  LCCC {got[:2]}',flush=True)
    failures=sum(not r['pass'] for r in rows)
    report={'schema':1,'passed':len(rows)-failures,'total':len(rows),'gcc_version':version,'rows':rows}
    if ns.json:Path(ns.json).write_text(json.dumps(report,indent=2)+'\n')
    print(f'backlog50 expressions: {len(rows)-failures}/{len(rows)} passed')
    return bool(failures)

if __name__=='__main__':raise SystemExit(main())
