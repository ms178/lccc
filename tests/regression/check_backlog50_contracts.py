#!/usr/bin/env python3
"""Live GCC 16.2 checks for backlog50 items 20--25.

Compares real compilation status and distinct primary diagnostic text/severity.
Four-target anchors: i686 uses GCC -m32; ARM/RISC-V use host source oracle.
Type-sensitive static assertions are compilation controls, not warning proxies.
"""
from __future__ import annotations
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
from check_backlog50_expressions import Case, ENV, ROOT, signature

FIXTURE=ROOT/'tests/regression/fixtures/backlog50_contracts.json'
ANCHORS=[Case(r['item'],r['name'],r['source'],tuple(r['flags']),r['name']!='write-generic') for r in json.loads(FIXTURE.read_text())]

def controls():
    rows=[]
    def add(item,name,source,flags=()):rows.append(Case(item,name,source,tuple(flags)))
    for name,source in [
        ('const-init','const char *p="x";'),
        ('array-init','char p[]="x";void f(void){p[0]=0;}'),
        ('mutable-pointer','void f(char *p){p[0]=0;}'),
        ('explicit-cast','char *f(void){return (char*)"x";}'),
        ('const-generic','_Static_assert(_Generic("x", const char*:1,default:0),"literal const");'),
        ('const-offset','_Static_assert(_Generic("x"+1, const char*:1,default:0),"offset const");'),
        ('const-conditional','char *f(int x,char *p){return x?"x":p;}'),
        ('const-deref','void f(void){*"x"=0;}'),
        ('wide-init','int *p=L"x";'),
        ('char16-init','unsigned short *p=u"x";'),
        ('wide-deref','void f(void){*L"x"=0;}'),
        ('char16-deref','void f(void){*u"x"=0;}'),
    ]:add(20,'write/'+name,source,('-Wwrite-strings',))
    add(20,'write/quiet-mutation','void f(void){*"x"=0;}',('-w','-Wwrite-strings'))
    for flags,expected in [(('-w','-Wwrite-strings'),1),(('-Wwrite-strings','-w'),1),(('-w','-Wwrite-strings','-Wno-write-strings'),0)]:
        add(20,'write/quiet-generic/'+str(flags),'_Static_assert(_Generic("x",const char*:1,char*:0)=='+str(expected)+',"quiet must not erase type semantics");',flags)
    for name,source in [
        ('lexical','_Static_assert(_Generic("x",char*:1,default:0),"before");\n#pragma GCC diagnostic warning "-Wwrite-strings"\n_Static_assert(_Generic("x",const char*:1,default:0),"after");'),
        ('declarations','char*p="x";\n#pragma GCC diagnostic warning "-Wwrite-strings"\nchar*q="x";'),
        ('pop-sticky','#pragma GCC diagnostic push\n#pragma GCC diagnostic warning "-Wwrite-strings"\n#pragma GCC diagnostic pop\n_Static_assert(_Generic("x",const char*:1,char*:0),"after pop");'),
    ]:add(20,'write/pragma/'+name,source)
    add(20,'write/short-wide-deref','void f(void){*L"x"=0;}',('-Wwrite-strings','-fshort-wchar'))
    add(20,'write/disabled','_Static_assert(_Generic("x", char*:1,default:0),"mutable literal");',('-Wwrite-strings','-Wno-write-strings'))
    for name,source in [
        ('array-div','__SIZE_TYPE__ f(void){int p[3];return sizeof p/sizeof *p;}'),
        ('unrelated-element','__SIZE_TYPE__ f(int *p){return sizeof(p)/sizeof(char);}'),
        ('explicit-pointer-type','__SIZE_TYPE__ f(void){return sizeof(int*)/sizeof(int);}'),
        ('parameter-div','__SIZE_TYPE__ f(int p[3]){return sizeof p/sizeof *p;}'),
        ('pointer-parameter','__SIZE_TYPE__ f(int *p){return sizeof p;}'),
        ('parameter-shadow','__SIZE_TYPE__ f(int p[3]){{int p[4];return sizeof p;}}'),
        ('parameter-inner','__SIZE_TYPE__ f(int p[3][4]){return sizeof *p;}'),
        ('parameter-address','__SIZE_TYPE__ f(int p[3]){return sizeof &p;}'),
    ]:add(21,'sizeof/'+name,source,('-Wall',))
    memory='void *memcpy(void*,const void*,__SIZE_TYPE__);void *memset(void*,int,__SIZE_TYPE__);'
    for name,body in [
        ('deref','memcpy(p,q,sizeof(*p));'),('explicit','memcpy(p,q,8);'),
        ('array','int a[3],b[3];memcpy(a,b,sizeof(a));'),
        ('same-sizeof-type','memcpy(p,q,sizeof(int*));'),
        ('memset','memset(p,0,sizeof(p));'),
    ]:add(21,'memory/'+name,memory+'void f(int *p,int *q){'+body+'}',('-Wsizeof-pointer-memaccess',))
    add(21,'memory/no-builtin',memory+'void f(int *p,int *q){memcpy(p,q,sizeof(p));}',('-Wsizeof-pointer-memaccess','-fno-builtin'))
    # A pointer object can itself be the copied value. Checking the other
    # operand's pointer type before the pointee-size contract rejects valid
    # memcpy(&value, raw_bytes, sizeof value), even though GCC accepts it.
    pointer_memory = memory + 'void *memmove(void*,const void*,__SIZE_TYPE__);int memcmp(const void*,const void*,__SIZE_TYPE__);'
    for name,source in [
        ('load','void *f(const void*q){void*p;memcpy(&p,q,sizeof p);return p;}'),
        ('store','void f(void*q,void*p){memcpy(q,&p,sizeof p);}'),
        ('other-size-expression','void *f(void*q){void*p;memcpy(&p,q,sizeof q);return p;}'),
        ('explicit-type','void *f(void*q){void*p;memcpy(&p,q,sizeof(void*));return p;}'),
        ('member','struct S{void*p;};void f(struct S*s,void*q){memcpy(&s->p,q,sizeof s->p);}'),
        ('dereference','void f(void**p,void*q){memcpy(p,q,sizeof *p);}'),
        ('array','void f(void*q){void*p[2];memcpy(p,q,sizeof p[0]);}'),
        ('nested-pointer','void f(void***p,void**q){memcpy(p,q,sizeof(void**));}'),
        ('function-pointer','void f(void(**p)(int name),void(*q)(int other)){memcpy(p,&q,sizeof q);}'),
        ('qualified','void f(const int**p,const int*q){memcpy(p,q,sizeof q);}'),
        ('pointer-to-array','void f(int(**p)[4],int(*q)[4]){memcpy(p,q,sizeof q);}'),
        ('cast-destination','void f(void*p,void*q){memcpy((void*)&p,q,sizeof p);}'),
        ('cast-source','void f(void*p,void*q){memcpy(q,(void*)&p,sizeof p);}'),
        ('memmove','void f(void*p,void*q){memmove(&p,q,sizeof p);}'),
        ('memcmp','int f(void*p,void*q){return memcmp(&p,q,sizeof p);}'),
        ('memset','void f(void*p){memset(&p,0,sizeof p);}'),
        ('unrelated-void-pointer','void f(void*p,void*q){void*r=0;memcpy(p,q,sizeof r);}'),
        ('bad-same-void-pointer','void f(void*p,void*q){memcpy(p,q,sizeof p);}'),
        ('bad-sizeof-pointer-to-pointer','void f(void**p,void*q){memcpy(p,q,sizeof p);}'),
        ('bad-both-pointer-to-pointer','void f(void**p,void**q){memcpy(p,q,sizeof p);}'),
        ('bad-incompatible-pointee','void f(int**p,char*q){memcpy(p,q,sizeof q);}'),
        ('bad-unrelated-int-pointer','void f(int*p,int*q){int*r=0;memcpy(p,q,sizeof r);}'),
    ]:
        for flags in [('-Wsizeof-pointer-memaccess',),('-Werror=sizeof-pointer-memaccess',),('-Wno-sizeof-pointer-memaccess','-Werror')]:
            add(21,'pointer-object/'+name+'/'+str(flags),pointer_memory+source,flags)
    for name,source in [
        ('nonnull-valid','void take(void*) __attribute__((nonnull));void f(int *p){take(p);}'),
        ('nonnull-unannotated','void take(void*);void f(void){take(0);}'),
        ('nonnull-other-index','void take(void*,void*) __attribute__((nonnull(2)));void f(int *p){take(0,p);}'),
        ('nonnull-second','void take(void*,void*) __attribute__((nonnull(2)));void f(int *p){take(p,(void*)0);}'),
        ('nonnull-all','void take(void*,int,void*) __attribute__((nonnull));void f(void){take(0,0,0);}'),
        ('nonnull-typed-zero','void take(int*) __attribute__((nonnull));void f(void){take((int*)0);}'),
        ('nonnull-member','typedef void Fn(int*) __attribute__((nonnull));struct S{Fn *p;};void f(struct S *s){s->p(0);}'),
        ('nonnull-redecl','void take(int*) __attribute__((nonnull));void take(int*);void f(void){take(0);}'),
        ('nonnull-shadow','void take(int*) __attribute__((nonnull));void f(void (*take)(int*)){take(0);}'),
        ('nonnull-compare-control','int f(int *p){return p==0;}'),
        ('nonnull-compare-negate','__attribute__((nonnull)) int f(int *p){return !p;}'),
        ('nonnull-compare-nonzero','__attribute__((nonnull)) int f(int *p,int *q){return p==q;}'),
        ('nonnull-param-shadow','__attribute__((nonnull)) int f(int *p){{int *p=0;return p==0;}}'),
        ('nonnull-unused-context','int take(int*) __attribute__((nonnull));int f(void){return sizeof(take(0));}'),
    ]:add(22,name,source,('-Wnonnull','-Wnonnull-compare'))
    printf='int printf(const char*,...);'
    for name,source,flags in [
        ('format-correct',printf+'void f(void){printf("%d %s %f",1,"a",2.0);}',('-Wformat=2',)),
        ('format-positional',printf+'void f(void){printf("%2$d %1$d",1,2);}',('-Wformat',)),
        ('format-positional-prefix','int report(int,const char*,int,...) __attribute__((format(printf,2,4)));void f(void){report(0,"%1$d",0,1.0);}',('-Wformat',)),
        ('format-no-builtin',printf+'void f(void){printf("%d",1.0);}',('-Wformat','-fno-builtin')),
        ('format-shadow','void f(int (*printf)(const char*,...)){printf("%d",1.0);}',('-Wformat',)),
        ('format-attribute-no-builtin','int report(const char*,...) __attribute__((format(printf,1,2)));void f(void){report("%d",1.0);}',('-Wformat','-fno-builtin')),
        ('format-attribute-shadow','int report(const char*,...) __attribute__((format(printf,1,2)));void f(int (*report)(const char*,...)){report("%d",1.0);}',('-Wformat',)),
        ('format-member','typedef int Fn(const char*,...) __attribute__((format(printf,1,2)));struct S{Fn *p;};void f(struct S *s){s->p("%d",1.0);}',('-Wformat',)),
        ('format-arg-control','char *translate(const char*) __attribute__((format_arg(1)));'+printf+'void f(void){printf(translate("%d"),1);}',('-Wformat=2',)),
        ('format-arg-nested','char *translate(const char*) __attribute__((format_arg(1)));'+printf+'void f(void){printf(translate(translate("%d")),1.0);}',('-Wformat=2',)),
        ('format-arg-unannotated','char *translate(const char*);'+printf+'void f(void){printf(translate("%d"),1.0);}',('-Wformat=2',)),
        ('format-nonliteral-zero',printf+'void f(char *p){printf(p);}',('-Wformat','-Wformat-nonliteral')),
        ('format-security-overlap',printf+'void f(char *p){printf(p);}',('-Wformat=2',)),
        ('format-extra-suppressed',printf+'void f(void){printf("",1);}',('-Wformat','-Wno-format-extra-args')),
        ('format-zero-suppressed',printf+'void f(void){printf("");}',('-Wformat','-Wno-format-zero-length')),
        ('format-signed-constant',printf+'void f(void){printf("%d",1u);}',('-Wformat','-Wformat-signedness')),
        ('format-signed-disabled',printf+'void f(unsigned x){printf("%d",x);}',('-Wformat',)),
        ('format-va-list','int vprintf(const char*,__builtin_va_list);void f(__builtin_va_list ap){vprintf("%d",ap);}',('-Wformat=2',)),
        ('format-unchecked-attr','int report(const char*,...) __attribute__((format(printf,1,0)));void f(void){report("%d",1.0);}',('-Wformat',)),
    ]:add(23,name,source,flags)
    for name,fmt,args in [
        ('width','%*d','1.0,2'), ('precision','%.*d','1.0,2'),
        ('pos-width','%2$*1$d','1.0,2'), ('pos-precision','%2$.*1$d','1.0,2'),
        ('missing-width','%*d',''), ('missing-precision','%.*d',''),
        ('small-integers','%hhd %hhu %hd %hu','1.,2.,3.,4.'),
        ('missing-small','%hhd',''), ('star-controls','%2$*1$.*3$d','2,3,4'),
    ]:
        add(23,'format-edge/'+name,printf+'void f(void){printf("'+fmt+'"'+(','+args if args else '')+');}',('-Wformat=2',))
    # Operand syntax/ranges are checked before adding a nontrivial call prefix,
    # and before reporting the conversion's argument-type diagnostics.
    for name,fmt,args in [
        ('zero','%0$d','1'), ('out-of-range','%2$d','1'),
        ('host-max','%18446744073709551615$d','1'),
        ('int-max-plus-one','%2147483648$d','1'),
        ('decimal-overflow','%999999999999999999999999999999999$d','1'),
        ('width-overflow','%*18446744073709551615$d','1'),
        ('precision-zero','%.*0$d','1'), ('width-zero','%*0$d','1'),
        ('no-args','%1$d',''), ('one-gap','%2$.*3$d','1,2,3'),
        ('two-gaps','%3$d','1,2,3'), ('gap-and-extra','%2$d','1,2,3'),
        ('mixed-after-sequential','%d %2$d','1,2'),
        ('mixed-after-positional','%2$d %d','1,2'),
        ('width-mode','%*2$d','1,2'), ('missing-width-index','%2$*d','1,2'),
        ('missing-precision-index','%2$.*d','1,2'),
        ('grammar-before-types','%*2$d','1,2.0'),
        ('percent-control','%1$d %% %2$d','1,2'),
        ('errno-control','%1$d %m %2$d','1,2'),
    ]:
        add(23,'format-position/'+name,printf+'void f(void){printf("'+fmt+'"'+(','+args if args else '')+');}',('-Wformat=2',))
    prefix='int report(int,const char*,int,...) __attribute__((format(printf,2,4)));'
    for fmt in ['%0$d','%2$d','%18446744073709551615$d','%*18446744073709551615$d']:
        for flags in [('-Wformat=2',),('-Werror=format',),('-Wno-format',)]:
            add(23,'format-position/prefix/'+fmt+'/'+str(flags),prefix+'void f(void){report(0,"'+fmt+'",0,1);}',flags)
    for fmt in ['%0$d','%2$d','%2147483648$d']:
        add(23,'format-position/va/'+fmt,'int vprintf(const char*,__builtin_va_list);void f(__builtin_va_list ap){vprintf("'+fmt+'",ap);}',('-Wformat=2',))
    for attr in ['format(printf,0,2)','format(printf,4,2)','format_arg(0)','format_arg(4)']:
        source=('char*f(char*)' if 'format_arg' in attr else 'void f(char*,...)')+' __attribute__(('+attr+'));'
        for flags in [('-Wattributes',),('-Werror=attributes',),('-Wno-attributes',)]:
            add(23,'invalid-attribute/'+attr+'/'+str(flags),source,flags)
    scanf='int scanf(const char*,...);'
    for name,source in [
        ('scanf-correct','void f(int *p,float *f,double *d,char *s){scanf("%d %f %lf %s",p,f,d,s);}'),
        ('scanf-width-suppression','void f(int *p){scanf("%*d %3d",p);}'),
        ('scanf-lengths','void f(signed char *c,short *s,long *l,long long *q){scanf("%hhd %hd %ld %lld",c,s,l,q);}'),
        ('scanf-pointer','void f(void **p){scanf("%p",p);}'),
        ('scanf-set','void f(char *p){scanf("%[a-z]",p);}'),
        ('scanf-set-type','void f(int *p){scanf("%[a-z]",p);}'),
        ('scanf-set-negated','void f(int *p){scanf("%[^]a]",p);}'),
        ('scanf-allocate','void f(char **p){scanf("%ms",p);}'),
        ('scanf-wrong','void f(double *p){scanf("%f",p);}'),
        ('scanf-custom','int read_values(const char*,...) __attribute__((format(scanf,1,2)));void f(float *p){read_values("%d",p);}'),
    ]:add(23,name,scanf+source,('-Wformat',))
    for name,fmt,args in [
        ('pointer-gap','%2$d','a,b'), ('integer-gap','%2$d','3,b'),
        ('trailing-pointer','%2$d','a,b,c'), ('zero','%0$d','a'),
        ('suppression-control','%*d %1$d','a'),
    ]:
        add(23,'scanf-position/'+name,scanf+'void f(int*a,int*b,int*c){scanf("'+fmt+'",'+args+');}',('-Wformat=2',))
    for name,source in [
        ('deprecated-alias','typedef int Old __attribute__((deprecated));typedef Old Fresh;Fresh x;'),
        ('deprecated-typedef-shadow','typedef int Old __attribute__((deprecated));void f(void){typedef int Old;Old x;(void)x;}'),
        ('deprecated-tag-shadow','struct __attribute__((deprecated)) S {int x;};int f(void){struct S{int x;};struct S s={1};return s.x;}'),
        ('deprecated-tag-restored','struct __attribute__((deprecated)) S {int x;};void f(void){{struct S{int y;};struct S s;(void)s;}struct S s;(void)s;}'),
        ('deprecated-tag-typedef','struct __attribute__((deprecated)) S {int x;};typedef struct S Alias;Alias x;'),
        ('deprecated-enum','enum __attribute__((deprecated)) E{A};enum E x;'),
        ('deprecated-member-direct','struct S{int x __attribute__((deprecated));};int f(struct S s){return s.x;}'),
        ('deprecated-sibling','struct S{int x __attribute__((deprecated)),y;};int f(struct S s){return s.y;}'),
        ('deprecated-member-shadow','struct S{int x __attribute__((deprecated));};int f(void){struct S{int x;};struct S s={0};return s.x;}'),
        ('deprecated-member-nested','struct S{struct {int x __attribute__((deprecated));};};int f(struct S s){return s.x;}'),
        ('unavailable-member-quiet','struct S{int x __attribute__((unavailable));};int f(struct S s){return s.x;}'),
        ('deprecated-unused-type','typedef int Old __attribute__((deprecated));'),
    ]:add(24,name,source,('-w',) if 'quiet' in name else ())
    wur='typedef int Fn(void) __attribute__((warn_unused_result));'
    for name,source in [
        ('wur-member-attribute','struct S{int (*p)(void) __attribute__((warn_unused_result));};void f(struct S *s){s->p();}'),
        ('wur-member-used',wur+'struct S{Fn *p;};int f(struct S *s){return s->p();}'),
        ('wur-member-sibling',wur+'struct S{Fn *p;int (*q)(void);};void f(struct S *s){s->q();}'),
        ('wur-type-shadow',wur+'void f(void *p){typedef int Fn(void);((Fn*)p)();}'),
        ('wur-cast-removes','int fn(void) __attribute__((warn_unused_result));void f(void){((int(*)(void))fn)();}'),
        ('wur-cast-reapplies',wur+'int fn(void);void f(void){((Fn*)fn)();}'),
        ('wur-returned-used',wur+'Fn *make(void);int f(void){return make()();}'),
        ('wur-nested-return',wur+'typedef Fn *(*Factory)(void);Factory make(void);void f(void){make()()();}'),
        ('wur-void-cast',wur+'void f(Fn *p){(void)p();}'),
        ('wur-sizeof',wur+'int f(Fn *p){return sizeof(p());}'),
        ('wur-unrelated','typedef int Fn(void) __attribute__((warn_unused_result));typedef int Plain(void);void f(Plain *p){p();}'),
        ('wur-type-identity','typedef int Fn(void) __attribute__((warn_unused_result));typedef int Plain(void);_Static_assert(__builtin_types_compatible_p(Fn,Plain),"diagnostics must not change compatibility");'),
    ]:add(25,name,source)
    for name,source in [
        ('nonnull-index-high','void f(void*) __attribute__((nonnull(2)));'),
        ('nonnull-index-type','void f(int) __attribute__((nonnull(1)));'),
        ('nonnull-index-zero','void f(void*) __attribute__((nonnull(0)));'),
        ('format-variadic-index','int report(const char*,...) __attribute__((format(printf,1,3)));'),
        ('format-index-type','int report(int,...) __attribute__((format(printf,1,2)));'),
        ('format-no-variadic','int report(const char*) __attribute__((format(printf,1,2)));'),
        ('format-arg-type','char *translate(int) __attribute__((format_arg(1)));'),
    ]:add(22 if name.startswith('nonnull') else 23,name,source)
    return rows


def policy():
    rows=[]
    subjects=[c for c in ANCHORS if c.name in ['write-init','sizeof-pointer','sizeof-array','sizeof-memory','nonnull','nonnull-param','format-custom','scanf','format-arg','format-unknown','format-empty','format-extra','format-nonliteral','format-signed','format-y2k','deprecated-typedef','deprecated-tag','deprecated-member','unavailable-member','wur-member','wur-cast','wur-returned']]
    for c in subjects:
        leaf={20:'write-strings',21:{'sizeof-pointer':'sizeof-pointer-div','sizeof-array':'sizeof-array-argument','sizeof-memory':'sizeof-pointer-memaccess'}.get(c.name),22:'nonnull-compare' if c.name=='nonnull-param' else 'nonnull',23:'format',24:'deprecated-declarations',25:'unused-result'}[c.item]
        for flags in [(),('-Wall',),('-Wextra',),('-Wall','-Wextra'),(f'-Wno-{leaf}','-Wall'),(f'-Werror={leaf}',),(f'-W{leaf}','-Werror',f'-Wno-error={leaf}'),('-w',f'-Werror={leaf}'),(f'-Wno-error={leaf}',)]:
            rows.append(Case(c.item,c.name+'/policy/'+' '.join(flags),c.source,flags))
        for pragma,flags in [('ignored',(f'-Werror={leaf}',)),('warning',(f'-Wno-{leaf}',))]:
            rows.append(Case(c.item,c.name+'/pragma-'+pragma,f'#pragma GCC diagnostic {pragma} "-W{leaf}"\n'+c.source,flags))
    return rows


def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc',default='target/fastbuild/lccc');ap.add_argument('--gcc',default='gcc-16')
    ap.add_argument('--require-cross',action='store_true');ap.add_argument('--json');ap.add_argument('--items')
    ns=ap.parse_args();version=subprocess.check_output([ns.gcc,'-dumpfullversion'],text=True).strip()
    if version!='16.2.0':raise SystemExit('requires GCC 16.2.0, not '+version)
    selected=set(map(int,ns.items.split(','))) if ns.items else None
    cases=[c for c in ANCHORS+controls()+policy() if selected is None or c.item in selected]
    lccc=str(Path(ns.lccc).resolve());targets=[('x86_64',lccc)]
    for arch,file in [('i686','lccc-i686'),('aarch64','lccc-arm'),('riscv64','lccc-riscv')]:
        candidate=Path(lccc).with_name(file)
        if candidate.is_file():targets.append((arch,str(candidate)))
        elif ns.require_cross:raise SystemExit('missing target '+arch)
    rows=[]
    with tempfile.TemporaryDirectory(prefix='lccc-backlog50-contract-') as td:
        p=Path(td)/'probe.c'
        def run(compiler,c,arch):
            p.write_text(c.source+'\n')
            flags=['-m32'] if arch=='i686' and compiler==ns.gcc else []
            cmd=[compiler,'-std=gnu17','-O1','-fdiagnostics-color=never',*flags,*c.flags,'-S',str(p),'-o',str(Path(td)/'probe.s')]
            r=subprocess.run(cmd,env=ENV,capture_output=True,text=True,timeout=40)
            return r.returncode,signature(r.stderr),r.stderr
        for c in cases:
            for arch,compiler in targets if c in ANCHORS or c.name.startswith('pointer-object/') else targets[:1]:
                gcc=run(ns.gcc,c,arch);got=run(compiler,c,arch)
                ok=gcc[:2]==got[:2] and (not c.positive or bool(gcc[1]))
                ok=ok and 'tolerated but not implemented' not in got[2]
                rows.append({'item':c.item,'name':c.name,'target':arch,'pass':ok,'gcc':gcc,'lccc':got})
                if not ok:print(f'FAIL {c.item} {c.name}/{arch}\n  GCC {gcc[:2]}\n  LCCC {got[:2]}',flush=True)
    failures=sum(not r['pass'] for r in rows)
    report={'schema':1,'passed':len(rows)-failures,'total':len(rows),'gcc_version':version,'rows':rows}
    if ns.json:Path(ns.json).write_text(json.dumps(report,indent=2)+'\n')
    print(f'backlog50 contracts: {len(rows)-failures}/{len(rows)} passed')
    return bool(failures)

if __name__=='__main__':raise SystemExit(main())
