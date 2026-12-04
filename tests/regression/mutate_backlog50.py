#!/usr/bin/env python3
"""Opt-in compiled missing-effect mutation for backlog50's 25 selected items.

One compound implementation mutant, not 25 independent builds. Compiles the
actual Rust changes with fastbuild/8 GiB swap and uses the ordinary live GCC
source gates. Preserves negative source controls and byte-identical object
artifacts. Restores exact source bytes and all six production binaries even on
failure; Cargo caches are not restored. Never runs during normal test discovery.
"""
from __future__ import annotations
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from mutate_backlog25 import BINS, ROOT, sha


def edits():
    changes={}
    def replace(path,old,new):
        text=changes.get(path,(ROOT/path).read_text())
        if text.count(old)!=1:raise AssertionError(f'mutation anchor drift: {path}: {old!r}')
        changes[path]=text.replace(old,new,1)
    kinds='''UnusedLabel UnusedButSetParameter UnusedLocalTypedefs EmptyBody DanglingElse
        LogicalOp LogicalNotParentheses BoolCompare BoolOperation IntInBoolContext
        Address ArrayCompare TautologicalCompare DuplicatedCond DuplicatedBranches
        ShiftNegativeValue ShiftOverflow ShiftCountNegative ShiftCountOverflow
        PointerArith NestedExterns FloatEqual SizeofPointerDiv SizeofArrayArgument
        SizeofPointerMemaccess NonNull NonNullCompare Format FormatSecurity
        FormatExtraArgs FormatZeroLength FormatNonliteral FormatSignedness FormatY2k
        DeprecatedDeclarations UnusedResult'''.split()
    signature='pub fn warning_with_kind(&mut self, message: impl Into<String>, span: Span, kind: WarningKind) {'
    replace('src/common/error.rs',signature,signature+'\n        if matches!(kind, '+' | '.join('WarningKind::'+k for k in kinds)+') { return; }')
    replace('src/common/error.rs','let (state, message, hard) = if let Some(message) = &attrs.unavailable {',
            'let (state, message, hard) = if let Some(message) = attrs.unavailable.as_ref().filter(|_| false) {')
    replace('src/frontend/sema/analysis.rs','self.result.type_context.write_strings_from =\n            self.diagnostics.borrow().write_strings_start();',
            'self.result.type_context.write_strings_from = None;')
    return changes


def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--run',action='store_true');ap.add_argument('--self-test',action='store_true')
    ap.add_argument('--baseline',default='target/backlog-50/base/lccc',help='preserved compiler for artifact controls')
    ap.add_argument('--work-dir',type=Path,default=ROOT/'target/backlog50-mutation')
    ns=ap.parse_args();mutations=edits()
    if ns.self_test:
        assert len(mutations)==2
        print('implementation mutation anchors: PASS (2 files, 25 selected effects)');return 0
    if not ns.run:ap.error('--run is required; this temporarily edits production sources')
    work=ns.work_dir.resolve()
    if work==ROOT or not work.is_relative_to(ROOT):ap.error('work-dir must be below this checkout')
    work.mkdir(parents=True,exist_ok=True)
    saved=work/'validated-binaries';saved.mkdir(exist_ok=True)
    backups={f:(ROOT/f).read_bytes() for f in mutations}
    hashes={}
    for binary in BINS:
        shutil.copy2(ROOT/'target/fastbuild'/binary,saved/binary)
        hashes[binary]=sha((saved/binary).read_bytes())
    env=dict(os.environ,LC_ALL='C',LCCC_SWAP_SIZE='8G',LCCC_BUILD_JOBS='1',CARGO_BUILD_JOBS='1')
    env.pop('LCCC_STRICT_OPTIONS',None)
    def gates(stage):
        all_rows=[];statuses={}
        for kind in ['expressions','contracts','followups']:
            output=work/f'{stage}-{kind}.json'
            cmd=[sys.executable,f'tests/regression/check_backlog50_{kind}.py','--require-cross','--json',str(output)]
            if kind=='followups':cmd+=['--baseline',ns.baseline]
            with (work/f'{stage}-{kind}.log').open('w') as log:
                r=subprocess.run(cmd,cwd=ROOT,env=env,stdout=log,stderr=subprocess.STDOUT,timeout=300)
            if r.returncode not in (0,1) or not output.is_file():raise AssertionError(f'{stage}/{kind}: missing evidence or unexpected status {r.returncode}')
            data=json.loads(output.read_text());statuses[kind]=r.returncode
            for row in data['rows']:
                all_rows.append(dict(row,gate=kind,passed=row['pass_'] if kind=='followups' else row['pass']))
        return all_rows,statuses
    try:
        good,statuses=gates('validated')
        if any(statuses.values()) or any(not r['passed'] for r in good):raise AssertionError('production gates must pass before mutation')
        for path,text in mutations.items():(ROOT/path).write_text(text)
        with (work/'build.log').open('w') as log:
            subprocess.run(['bash','scripts/build_lccc_fast.sh'],cwd=ROOT,env=env,stdout=log,stderr=subprocess.STDOUT,timeout=1800,check=True)
        mutant=sha((ROOT/'target/fastbuild/lccc').read_bytes());assert mutant!=hashes['lccc']
        bad,statuses=gates('mutant')
        assert statuses==dict.fromkeys(statuses,1),statuses
        counts=Counter(r['item'] for r in bad if r['gate']!='followups' and not r['passed'])
        assert set(counts)==set(range(1,26)),f'surviving selected items: {set(range(1,26))-set(counts)}'
        # Source controls must not rely on the new positive qualifier effect:
        # an enabled const _Generic assertion is a positive semantic oracle,
        # not an ordinary silent-source control.
        names={'label-direct','label-computed','label-asm','typedef-used','typedef-sizeof','braces',
            'logical-one','logical-calls','logical-volatile','not-parens','not-bool',
            'array-decay','tautological-calls','tautological-volatile','write/array-init',
            'write/mutable-pointer','write/disabled','nonnull-valid','nonnull-unannotated',
            'nonnull-shadow','nonnull-param-shadow','format-correct','format-no-builtin',
            'format-shadow','format-attribute-shadow','scanf-correct','scanf-lengths','scanf-set',
            'deprecated-unused-type','deprecated-member-shadow','wur-unrelated','wur-type-identity'}
        controls=[r for r in bad if r['gate']!='followups' and r['name'] in names]
        assert len(controls)>=25 and all(r['passed'] for r in controls),[r['name'] for r in controls if not r['passed']]
        artifacts=[r for r in bad if r['gate']=='followups' and r['name'].startswith('artifact-')]
        assert len(artifacts)==64 and all(r['passed'] for r in artifacts)
        report=dict(schema=1,experiment='one compiled compound missing-effect mutant; not 25 independent builds',
            head=subprocess.check_output(['git','rev-parse','HEAD'],cwd=ROOT,text=True).strip(),
            validated_sha256=hashes,mutant_lccc_sha256=mutant,validated_rows=len(good),
            failed_effect_assertions=sum(counts.values()),negative_source_controls=len(controls),artifact_controls=len(artifacts),
            source_mutations={f:dict(before_sha256=sha(backups[f]),after_sha256=sha(text.encode())) for f,text in mutations.items()},
            items=[dict(item=i,failed_assertions=counts[i],example=next(dict(gate=r['gate'],name=r['name'],target=r['target']) for r in bad if r.get('item')==i and not r['passed'])) for i in range(1,26)])
        (work/'summary.json').write_text(json.dumps(report,indent=2)+'\n')
        print(f'compiled mutation: 25/25 selected effects killed, {sum(counts.values())} assertions; {len(controls)} source and {len(artifacts)} artifact controls preserved')
    finally:
        for path,data in backups.items():(ROOT/path).write_bytes(data)
        for binary in BINS:shutil.copy2(saved/binary,ROOT/'target/fastbuild'/binary)
        assert all((ROOT/path).read_bytes()==data for path,data in backups.items())
        assert all(sha((ROOT/'target/fastbuild'/b).read_bytes())==h for b,h in hashes.items())
        print('restored exact production source bytes and all six validated binaries')
    return 0

if __name__=='__main__':raise SystemExit(main())
