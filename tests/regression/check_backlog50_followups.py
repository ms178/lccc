#!/usr/bin/env python3
"""Exact K&R/paste locations, string-qualifier execution, and artifact identity.

No performance assertions. --baseline additionally byte-compares real object
artifacts with a preserved production compiler. GCC is exactly 16.2.0.
"""
from __future__ import annotations
import argparse
from collections import Counter
import shlex
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tempfile
from check_backlog50_expressions import ENV, ROOT, signature

LOCATIONS=[
    ('kr-unused','int f(a,b) int a __attribute__((unused)),b;{return 0;}','gnu17',('-Wunused-parameter',),'-S'),
    ('kr-result','__attribute__((warn_unused_result)) int f(x) int x; {return x;}void g(void){f(1);}','gnu17',('-Wunused-result',),'-S'),
    ('paste-plain','#define CAT(a,b) a##b\nconst void *p= CAT(u8,"x");\n','c90',(),'-E'),
    ('paste-line-comment','#define CAT(a,b) a##b\n#line 90 "virtual.c"\n/* a\nb */   CAT(u8,"x")\n','c90',(),'-E'),
    ('paste-newline','#define CAT(a,b) a##b\nconst void *p= CAT(\n   u8,"x");\n','c90',(),'-E'),
    ('paste-splice','#define CAT(a,b) a##b\nconst void *p= CAT(\\\n   u8,"x");\n','c90',(),'-E'),
]
# Definitions, nested wrappers, and expanded operands retain spelling provenance
# independently of the invocation location used by __LINE__.
LOCATIONS += [
    ('paste-body','#define F(s) u8##s\nF("x")','c90',(),'-E'),
    ('paste-nested','#define CAT(a,b) a##b\n#define F() CAT(u8,"x")\nF()','c90',(),'-E'),
    ('paste-object','#define F u8##"x"\nF','c90',(),'-E'),
    ('paste-body-line','#line 90 "virtual.c"\n#define F(s) u8##s\nF("x")','c90',(),'-E'),
    ('paste-wrapped-argument','#define CAT(a,b) a##b\n#define F(s) CAT(s,"x")\nF(u8)','c90',(),'-E'),
    ('paste-expanded-argument','#define CAT(a,b) a##b\n#define F(s) CAT(s,"x")\n#define U u8\nF(U)','c90',(),'-E'),
    ('paste-original-column','#define CAT(a,b) a##b\n#line 91 "virtual.c"\nint x;\n   CAT(u8,"x")','c90',(),'-E'),
    ('paste-body-comment','#define F(s) /*before*/ u8##s\nF("x")','c90',(),'-E'),
    ('paste-dual-args','#define CAT(a,b) a##b\n#define F(a,b) CAT(b,"x") CAT(a,"y")\nF(u8,u8)','c90',(),'-E'),
]

IDENTITY=[
    'int f(int x,int y){if(x<y)return x+y;return x-y;}',
    'int f(int x){int y=0;while(x>0){y+=x;x--;}return y;}',
    'int f(int *p,int n){int s=0;for(int i=0;i<n;i++)s+=p[i];return s;}',
    'typedef int Fn(int);struct S{Fn *p;};int f(struct S *s,int x){return s->p(x);}',
    'struct S{char a;int b;long long c;};__SIZE_TYPE__ f(void){return sizeof(struct S);}',
    'int f(int x){if(x)return 2;else return 2;}',
    'int f(int x){goto next;next:return x;}',
    'unsigned f(unsigned x){return (x<<3)^(x>>2);}',
]
RUNTIME='''
typedef int Fn(int) __attribute__((warn_unused_result));
static int plus(int x){return x+1;}
struct S{Fn *f;};
int main(void){struct S s={plus};
  return (s.f(40)!=41)||(_Generic("x",const char*:1,char*:0)!=EXPECT_CONST);
}
'''
DIAG=re.compile(r'^(.+?):(\d+):(\d+): (warning|error): (.*)$',re.M)

def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc',default='target/fastbuild/lccc');ap.add_argument('--gcc',default='gcc-16')
    ap.add_argument('--baseline');ap.add_argument('--json');ap.add_argument('--require-cross',action='store_true')
    ns=ap.parse_args()
    version=subprocess.check_output([ns.gcc,'-dumpfullversion'],text=True).strip()
    if version!='16.2.0':raise SystemExit('requires GCC 16.2.0')
    candidate=Path(ns.lccc).resolve();targets=[('x86_64',candidate)]
    for arch,file in [('i686','lccc-i686'),('aarch64','lccc-arm'),('riscv64','lccc-riscv')]:
        p=candidate.with_name(file)
        if p.is_file():targets.append((arch,p))
        elif ns.require_cross:raise SystemExit('missing '+arch)
    rows=[]
    def add(name,ok,**data):
        rows.append(dict(name=name,pass_=ok,**data))
        if not ok:print('FAIL',name,data,flush=True)
    with tempfile.TemporaryDirectory(prefix='lccc-backlog50-followup-') as td:
        td=Path(td);p=td/'probe.c'
        def run(compiler,source,flags,output='probe.o'):
            p.write_text(source+'\n');cmd=[str(compiler),*flags,str(p),'-o',str(td/output)]
            return subprocess.run(cmd,env=ENV,capture_output=True,text=True,timeout=50)
        for name,source,std,flags,mode in LOCATIONS:
            gcc=run(ns.gcc,source,[f'-std={std}',*flags,mode])
            expected=[(Path(f).name,int(l),int(c),sev,text) for f,l,c,sev,text in DIAG.findall(gcc.stderr)]
            for arch,compiler in targets:
                got=run(compiler,source,[f'-std={std}',*flags,mode])
                actual=[(Path(f).name,int(l),int(c),sev,text) for f,l,c,sev,text in DIAG.findall(got.stderr)]
                add(name+'/'+arch,expected==actual and gcc.returncode==got.returncode and bool(expected),gcc=expected,lccc=actual)
        for arch,compiler in targets:
            for i,source in enumerate(IDENTITY):
                quiet=run(compiler,source,['-std=gnu17','-O2','-w','-c']);a=(td/'probe.o').read_bytes() if quiet.returncode==0 else b''
                # Diagnostics must not rewrite IR or layout. This may warn; it
                # must emit exactly the same object as the same source under -w.
                warnings=run(compiler,source,['-std=gnu17','-O2','-Wall','-Wextra','-Wduplicated-branches','-c']);b=(td/'probe.o').read_bytes() if warnings.returncode==0 else b''
                add(f'artifact-warning-policy/{arch}/{i}',bool(a) and a==b,sha256=hashlib.sha256(a).hexdigest())
                if ns.baseline:
                    base=Path(ns.baseline).resolve()
                    if arch!='x86_64':base=base.with_name(compiler.name)
                    old=run(base,source,['-std=gnu17','-O2','-w','-c']);c=(td/'probe.o').read_bytes() if old.returncode==0 else b''
                    add(f'artifact-production-identity/{arch}/{i}',bool(a) and a==c,candidate_sha256=hashlib.sha256(a).hexdigest(),baseline_sha256=hashlib.sha256(c).hexdigest())
        for opt in ['-O0','-O1','-O2']:
            for enabled in [False,True]:
                flags=['-std=gnu17',opt,'-Wwrite-strings' if enabled else '-Wno-write-strings',f'-DEXPECT_CONST={int(enabled)}']
                results=[]
                for compiler in [ns.gcc,candidate]:
                    r=run(compiler,RUNTIME,flags,'probe.exe')
                    exe=subprocess.run([str(td/'probe.exe')],capture_output=True,text=True,timeout=10) if r.returncode==0 else r
                    results.append((r.returncode,signature(r.stderr),exe.returncode,exe.stdout,exe.stderr))
                add(f'runtime-qualifiers/{opt}/{enabled}',results[0]==results[1] and results[0][0]==0 and results[0][2]==0,results=results)
        # No GCC execution of this hostile accepted operand: its checker may
        # allocate/iterate proportional to the operand number. This is a local
        # compiler robustness/control contract, not an oracle parity claim.
        hostile='int vprintf(const char*,__builtin_va_list);void f(__builtin_va_list ap){vprintf("%2147483647$d",ap);}'
        for name,flags,expected in [
            ('warnings',['-Wformat'],0), ('errors',['-Werror=format'],1),
            ('quiet',['-Wformat','-w'],0),
        ]:
            got=run(candidate,hostile,['-std=gnu17','-S',*flags],'hostile.s')
            count=len(re.findall(r': (?:warning|error): format argument ',got.stderr))
            bounded=len(got.stderr.encode())<256*1024
            if name=='quiet':
                verdict=not got.stderr and count==0
            else:
                verdict=count==200 and ('too many '+name+' emitted;') in got.stderr
            add('robustness-format-va/'+name,got.returncode==expected and bounded and verdict,
                returncode=got.returncode,gap_diagnostics=count,stderr_bytes=len(got.stderr.encode()))
        # Precision, not performance: compile every benchmark translation unit
        # with its checked-in ISA flags. Reject a single excess diagnostic in
        # a family touched by this batch; never bless candidate-only wording.
        families=set("unused-label unused-but-set-parameter unused-local-typedefs empty-body dangling-else logical-op logical-not-parentheses bool-compare bool-operation int-in-bool-context address array-compare tautological-compare duplicated-cond duplicated-branches shift-negative-value shift-overflow shift-count-negative shift-count-overflow pointer-arith nested-externs float-equal sizeof-pointer-div sizeof-array-argument sizeof-pointer-memaccess nonnull nonnull-compare format format-extra-args format-zero-length format-nonliteral format-security format-y2k format-signedness deprecated-declarations unused-result".split())
        def relevant(stderr):
            result=[]
            for line in stderr.splitlines():
                match=re.search(r": warning: (.*) \[-W([^]]+)\]",line)
                if match and match[2].rstrip('=') in families:
                    result.append(match[2].rstrip('=')+':'+match[1])
            return Counter(result)
        corpus=sorted((ROOT/'tests/benchmark/programs').glob('*.c'))
        if not corpus:raise AssertionError('precision corpus is missing')
        for source in corpus:
            flags=shlex.split(source.with_suffix('.flags').read_text()) if source.with_suffix('.flags').is_file() else []
            results=[]
            for compiler in [ns.gcc,candidate]:
                result=subprocess.run([str(compiler),'-O2','-std=gnu17','-march=x86-64-v3','-Wall','-Wextra',*flags,'-S',str(source),'-o',str(td/'corpus.s')],env=ENV,capture_output=True,text=True,timeout=60)
                results.append(result)
            gcc,got=results
            extras=list((relevant(got.stderr)-relevant(gcc.stderr)).elements())
            add('precision/'+source.name,gcc.returncode==got.returncode==0 and not extras,extra_warnings=extras,gcc=(gcc.returncode,gcc.stderr),lccc=(got.returncode,got.stderr))
    report=dict(schema=1,gcc_version=version,passed=sum(r['pass_'] for r in rows),total=len(rows),rows=rows)
    if ns.json:Path(ns.json).write_text(json.dumps(report,indent=2)+'\n')
    print(f"backlog50 follow-ups: {report['passed']}/{report['total']} passed")
    return report['passed']!=report['total']

if __name__=='__main__':raise SystemExit(main())
