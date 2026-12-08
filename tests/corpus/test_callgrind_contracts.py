#!/usr/bin/env python3
"""Pure/mocked Callgrind orchestration; no compiler/program/Valgrind runs."""
import hashlib
import io
import importlib.util
from pathlib import Path
import os
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

REPO=Path(__file__).resolve().parents[2];sys.path.insert(0,str(REPO))
def load():
    spec=importlib.util.spec_from_file_location('cg_contract',REPO/'scripts/callgrind_ab.py')
    module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module);return module
cg=load()
from tools.corpus import process,schema


def ev(ir=100):return dict(Ir=ir,I1mr=1,D1mr=2,D1mw=3,ILmr=4,DLmr=5,DLmw=6,Bcm=7,Bim=8)
def result(rc=0,stdout=b'ok\n',failure=None):
    r=process.normalize((rc,stdout,b''));r['failure']=failure;return r


class CallgrindContract(unittest.TestCase):
    def test_import_no_discovery(self):
        with mock.patch.object(process,'run',side_effect=AssertionError('eager discovery')):load()
    def test_linker_order_matches_native_harness(self):
        with tempfile.TemporaryDirectory() as td, mock.patch.object(cg,'_run',return_value=result()) as run:
            out=Path(td)/'binary'
            cg.compile_program('wrapper cc','-O2 -Wl,--as-needed -lm -Xlinker --no-as-needed','source.c',out,include='-Ifake')
            self.assertEqual(run.call_args.args[0],['wrapper','cc','-Ifake','-O2','source.c','-Wl,--as-needed','-lm','-Xlinker','--no-as-needed','-o',str(out)])
    def test_missing_linker_operand_never_runs_compiler(self):
        with tempfile.TemporaryDirectory() as td, mock.patch.object(cg,'_run') as run:
            error=cg.compile_program('cc','-O2 -Xlinker','source.c',Path(td)/'binary',include='-Ifake')
            self.assertIn('compile infrastructure',error)
            run.assert_not_called()
    def test_no_builtin_shadow(self):self.assertFalse(hasattr(cg,'compile'));self.assertTrue(callable(cg.compile_program))
    def test_lazy_gcc_include(self):
        cg.gcc_include.cache_clear()
        with tempfile.TemporaryDirectory() as td,mock.patch.object(cg,'_run',return_value=result(stdout=(td+'\n').encode())) as run:
            self.assertEqual(cg.gcc_include('fake-gcc'),'-I'+td);self.assertEqual(run.call_count,1)
            self.assertEqual(cg.gcc_include('fake-gcc'),'-I'+td);self.assertEqual(run.call_count,1)
    def test_invalid_include_path(self):
        cg.gcc_include.cache_clear()
        with mock.patch.object(cg,'_run',return_value=result(stdout=b'/definitely/not/headers\n')):
            with self.assertRaises(ValueError):cg.gcc_include('fake-include')
    def test_geometry_fixed_and_visible_override(self):
        with mock.patch.dict(os.environ,{'LCCC_CG_D1':'65536,8,64'}):
            model,override=cg.geometry();self.assertEqual(model['I1'],'32768,8,64');self.assertEqual(model['LL'],'33554432,16,64')
            self.assertEqual(override['LCCC_CG_D1'],model['D1'])
    def test_invalid_geometry_rejected(self):
        for value in ('0,8,64','32768,8,63','abc','32769,8,64'):
            with mock.patch.dict(os.environ,{'LCCC_CG_I1':value}),self.assertRaises(ValueError):cg.geometry()
    def test_zero_Ir_both_sides(self):
        for a,b in ((ev(0),ev()),(ev(),ev(0))):
            with self.assertRaises(ValueError):cg.compare_events(a,b)
    def test_missing_negative_bool_counters_rejected(self):
        for events in ({'Ir':1},dict(ev(),D1mw=-1),dict(ev(),Ir=True)):
            with self.assertRaises(ValueError):cg.validate_events(events)
    def test_write_misses_included(self):
        m=cg.compare_events(ev(),ev(90));self.assertEqual(m['d1_misses'],[5,5]);self.assertEqual(m['ll_misses'],[15,15]);self.assertEqual(m['ir_ratio'],.9)
    def test_summary_strict_cardinality(self):
        with tempfile.TemporaryDirectory() as td:
            p=Path(td)/'counts';p.write_text('events: '+ ' '.join(ev())+'\nsummary: '+ ' '.join(map(str,ev().values()))+'\n')
            self.assertEqual(cg.parse_summary(p),ev())
            for text in ('events: Ir Ir\nsummary: 1 2\n','events: Ir\nsummary: 1 2\n','events: Ir\nsummary: x\n','events: Ir\nsummary: 0\n'):
                p.write_text(text)
                with self.assertRaises(ValueError):cg.parse_summary(p)
    def test_correctness_exit_AND_stdout(self):
        self.assertIsNone(cg.same_output(result(),result()))
        for other in (result(rc=-11),result(rc=77),result(rc=127),result(stdout=b'different'),result(failure='timeout')):
            self.assertIsNotNone(cg.same_output(result(),other))
    def test_compile_quoted_options_and_no_stale_binary(self):
        with tempfile.TemporaryDirectory() as td:
            out=Path(td)/'program';out.write_text('stale');out.chmod(0o755)
            with mock.patch.object(cg,'_run',return_value=result(rc=1)) as run:
                self.assertIsNotNone(cg.compile_program('fake-cc','-O2 -DNAME="a b"','source.c',out,include='-Ifake'))
                self.assertIn('-DNAME=a b',run.call_args.args[0]);self.assertFalse(out.exists())
    def test_bad_compile_flags_do_not_leave_an_old_process_receipt(self):
        with tempfile.TemporaryDirectory() as td:
            out=Path(td)/'program'
            for suffix in ('stdout','stderr','json'):
                Path(str(out)+'.compile.'+suffix).write_bytes(b'stale')
            with mock.patch.object(cg,'_run') as run:
                self.assertIn('infrastructure',cg.compile_program('cc','-O2 -Xlinker','x.c',out,include='-Ifake'))
                run.assert_not_called()
            self.assertFalse(Path(str(out)+'.compile.stdout').exists())
            self.assertFalse(Path(str(out)+'.compile.stderr').exists())
            receipt=schema.loads(Path(str(out)+'.compile.json').read_text())
            self.assertIn('infrastructure_error',receipt)

    def test_zero_exit_without_binary_is_failure(self):
        with tempfile.TemporaryDirectory() as td,mock.patch.object(cg,'_run',return_value=result()):
            self.assertIsNotNone(cg.compile_program('fake-cc','-O2','source.c',Path(td)/'missing',include='-Ifake'))
    def test_instrumented_output_checked_and_stale_counts_removed(self):
        with tempfile.TemporaryDirectory() as td:
            path=Path(td);(path/'program.cg').write_text('stale')
            with mock.patch.object(cg,'_run',return_value=result(stdout=b'wrong')):
                events,error,info=cg.callgrind(path/'program',path,expected_stdout=b'ok\n')
                self.assertIsNone(events);self.assertIn('stdout',error);self.assertFalse((path/'program.cg').exists())
                self.assertIn('process',info)

    def test_raw_streams_survive_failures_and_argv_is_retained(self):
        with tempfile.TemporaryDirectory() as td:
            prefix=Path(td)/'record'
            raw=process.normalize((9,b'partial output\x00',b'diagnostic'*500))
            with mock.patch.object(cg,'_run',return_value=raw):
                got,info=cg.run_recorded(['tool','argument with spaces'],12,prefix)
            self.assertEqual(got['returncode'],9)
            for stream in ('stdout','stderr'):
                self.assertEqual(Path(info['raw_outputs'][stream]).read_bytes(),raw[stream])
            receipt=schema.loads(Path(str(prefix)+'.json').read_text())
            self.assertEqual(receipt['command'],['tool','argument with spaces'])
            with mock.patch.object(cg,'_run',side_effect=OSError('missing tool')):
                with self.assertRaises(OSError): cg.run_recorded(['missing'],12,prefix)
            self.assertFalse(Path(str(prefix)+'.stdout').exists())
            self.assertFalse(Path(str(prefix)+'.stderr').exists())
            receipt=schema.loads(Path(str(prefix)+'.json').read_text())
            self.assertIn('infrastructure_error',receipt)



class MainContract(unittest.TestCase):
    def mock_measurement(self,outroot,events):
        def compiler(cmd,opt,src,out,**kw):
            out.write_bytes(b'dummy-not-a-compiler-output');out.chmod(0o755)
            cg.run_recorded([cmd,str(src),'-o',str(out)],180,str(out)+'.compile')
        with mock.patch.object(cg,'compile_program',side_effect=compiler),mock.patch.object(cg,'tool_identity',return_value={'version':'mock','sha256':'a'*64}),mock.patch.object(cg,'gcc_include',return_value='-Ifake'),mock.patch.object(cg,'_run',return_value=result()),mock.patch.object(cg,'callgrind',return_value=(events,None,{'mock':True})):
            return cg.main(['mock-mine','mock-ref','-O2','fib','--out-root',str(outroot)])
    def test_success_manifest_equal_paths_geometry_and_hashes(self):
        with tempfile.TemporaryDirectory() as td:
            root=Path(td);self.assertEqual(self.mock_measurement(root,ev()),0)
            doc=schema.loads((root/'manifest.json').read_text());self.assertEqual(doc['comparable'],1)
            self.assertEqual(len(doc['paths']['mine']),len(doc['paths']['ref']));self.assertEqual(Path(doc['paths']['mine']).name,'aa');self.assertEqual(Path(doc['paths']['ref']).name,'bb')
            self.assertTrue(doc['results']['fib']['correctness']['mine']['stdout_sha256'])
            self.assertIn('not PMU',doc['model'])

    def test_registered_semantics_reach_both_arms_after_caller_flags(self):
        for name in ('arith_loop','loop_patterns','switch_dispatch'):
            seen=[]
            def compiler(cmd,opt,src,out,**kw):
                seen.append((cmd,list(opt)))
                out.write_bytes(b'dummy');out.chmod(0o755)
                cg.run_recorded([cmd,str(src),'-o',str(out)],180,str(out)+'.compile')
            with self.subTest(workload=name),tempfile.TemporaryDirectory() as td, \
                 mock.patch.object(cg,'compile_program',side_effect=compiler), \
                 mock.patch.object(cg,'tool_identity',return_value={'version':'mock','sha256':'a'*64}), \
                 mock.patch.object(cg,'gcc_include',return_value='-Ifake'), \
                 mock.patch.object(cg,'_run',return_value=result()), \
                 mock.patch.object(cg,'callgrind',return_value=(ev(),None,{'mock':True})):
                code=cg.main(['mock-mine','mock-ref','--opt=-O2 -fno-wrapv',name,'--out-root',td])
                self.assertEqual(code,0)
                self.assertEqual(len(seen),2)
                for _,opts in seen:
                    self.assertGreater(opts.index('-fwrapv'),opts.index('-fno-wrapv'))
                contract=schema.loads((Path(td)/'manifest.json').read_text())['results'][name]['workload']
                self.assertEqual(contract['registry_id'],name)
                self.assertEqual(contract['effective_opt_tokens'],seen[0][1])
                self.assertIn('-fwrapv',contract['registry_flags'])

    def test_shared_sources_need_the_right_registry_identity_and_sizing_override(self):
        with self.assertRaisesRegex(ValueError,'ambiguous'):
            cg.workload_contract('fp_product_map')
        item,source=cg.workload_contract('fp_product_map','fp64_product_map')
        self.assertEqual(item.name,'fp64_product_map')
        self.assertEqual(source.name,'fp_product_map.c')
        options,registry,overrides=cg.effective_workload_options(['-O2'],item)
        self.assertIn('-DFP_MAP_DOUBLE',options)
        self.assertEqual(overrides,[])
        item,source=cg.workload_contract('linux_find_bit','linux_find_bit_scaled')
        options,registry,overrides=cg.effective_workload_options(['-O2','-DPASSES=128'],item)
        self.assertIn('-DPASSES=128',options)
        self.assertNotIn('-DPASSES=65536',options)
        self.assertEqual(overrides,['-DPASSES=65536'])
        with self.assertRaisesRegex(ValueError,'does not name'):
            cg.workload_contract('fib','switch_dispatch')
    def test_zero_Ir_failure_manifest_not_division_or_log_error(self):
        with tempfile.TemporaryDirectory() as td:
            root=Path(td);self.assertEqual(self.mock_measurement(root,ev(0)),2)
            doc=schema.loads((root/'manifest.json').read_text());self.assertEqual(doc['comparable'],0);self.assertIn('fib',doc['failures']);self.assertNotIn('geomean_ir_mine_over_ref',doc)
    def test_partial_failure_returns_failure_not_success(self):
        with tempfile.TemporaryDirectory() as td,mock.patch.object(cg,'_measure',return_value=1),mock.patch.object(cg,'geometry',return_value=({'I1':cg.CG_I1,'D1':cg.CG_D1,'LL':cg.CG_LL},{})):
            self.assertEqual(cg.main(['mock-a','mock-b','-O2','fib','--out-root',td]),1)
    def test_setup_error_manifest_observable(self):
        with tempfile.TemporaryDirectory() as td,mock.patch.object(cg,'gcc_include',side_effect=ValueError('missing GCC')):
            self.assertEqual(cg.main(['mock-a','mock-b','-O2','fib','--out-root',td]),2)
            self.assertIn('setup',schema.loads((Path(td)/'manifest.json').read_text())['failures'])
    def test_heavy_is_used_opt_in(self):
        with tempfile.TemporaryDirectory() as td,mock.patch.object(cg,'_measure',return_value=2) as measure:
            cg.main(['mock-a','mock-b','-O2','--heavy','--out-root',td]);self.assertTrue(cg.HEAVY<=set(measure.call_args.args[1]))

class MeasurementReceiptContract(unittest.TestCase):
    """Exercise _measure via main; mock subprocesses, not orchestration."""
    def test_compile_and_native_receipts_survive_success_and_error_arms(self):
        for failure in (None, 'compile-mine', 'compile-ref', 'native-mine', 'native-ref', 'infrastructure-ref', 'compile-infrastructure', 'flags'):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as td:
                root=Path(td)
                def run(command, timeout):
                    if '-o' in command:
                        binary=Path(command[command.index('-o')+1])
                        side='mine' if binary.parent.name=='aa' else 'ref'
                        if failure=='compile-infrastructure':raise OSError('injected compiler launch error')
                        if failure=='compile-'+side:return result(rc=1,stdout=b'compiler diagnostic')
                        binary.write_bytes(b'fake executable');binary.chmod(0o755)
                        return result(stdout=b'compiled')
                    side='mine' if Path(command[0]).parent.name=='aa' else 'ref'
                    if failure=='infrastructure-'+side:raise OSError('injected launch error')
                    return result(rc=1 if failure=='native-'+side else 0)
                with mock.patch.object(cg,'_run',side_effect=run),mock.patch.object(cg,'gcc_include',return_value='-Ifake'),mock.patch.object(cg,'tool_identity',return_value={'mock':True}),mock.patch.object(cg,'callgrind',return_value=(ev(),None,{'mock':True})):
                    code=cg.main(['mock-mine','mock-ref','-O2 -Xlinker' if failure=='flags' else '-O2','fib','--out-root',str(root)])
                self.assertEqual(code,0 if failure is None else 2)
                entry=schema.loads((root/'manifest.json').read_text())['results']['fib']
                for phase,suffix in (('compilation','compile'),('native','native')):
                    receipts=list(root.glob('*/fib.'+suffix+'.json'))
                    if not receipts:continue
                    self.assertEqual(len(entry[phase]),len(receipts))
                    for receipt in receipts:
                        side='mine' if receipt.parent.name=='aa' else 'ref'
                        info=entry[phase][side]
                        self.assertEqual(Path(info['receipt']['path']),receipt)
                        self.assertEqual(info['receipt']['sha256'],schema.file_hash(receipt))
                        saved=schema.loads(receipt.read_text())
                        for key in ('command','compiler','options'):
                            if key in saved:self.assertEqual(info[key],saved[key])
                        if 'infrastructure_error' in saved:
                            self.assertEqual(info['raw_outputs'],{})
                            self.assertIn('infrastructure_error',info)
                        else:
                            for stream in ('stdout','stderr'):
                                raw=Path(info['raw_outputs'][stream]).read_bytes()
                                self.assertEqual(hashlib.sha256(raw).hexdigest(),info['process'][stream+'_sha256'])


class ReceiptFailureDiagnostics(unittest.TestCase):
    """A secondary evidence-read failure must not hide why execution failed."""

    def measurement(self, root, *, phase, side, fault, primary=OSError):
        original_receipt = cg.process_receipt

        def run(command, timeout):
            if '-o' in command:
                binary = Path(command[command.index('-o') + 1])
                current = 'mine' if binary.parent.name == 'aa' else 'ref'
                if phase == 'compile' and current == side:
                    return process.normalize((1, b'', b'primary compiler diagnostic'))
                binary.write_bytes(b'fake executable; never executed')
                binary.chmod(0o755)
                return result()
            current = 'mine' if Path(command[0]).parent.name == 'aa' else 'ref'
            if phase == 'native' and current == side and primary is not None:
                raise primary('primary native launch failure')
            return result()

        def receipt(prefix):
            path = Path(str(prefix) + '.json')
            current = 'mine' if path.parent.name == 'aa' else 'ref'
            if str(prefix).endswith('.' + phase) and current == side:
                if fault == 'missing':
                    path.unlink()
                elif fault == 'malformed':
                    path.write_text('{not JSON')
                elif fault == 'non-object':
                    path.write_text('[]')
                else:
                    raise AssertionError('unknown fixture fault')
            return original_receipt(prefix)

        with mock.patch.object(cg, '_run', side_effect=run), \
                mock.patch.object(cg, 'gcc_include', return_value='-Ifake'), \
                mock.patch.object(cg, 'tool_identity', return_value={'mock': True}), \
                mock.patch.object(cg, 'process_receipt', side_effect=receipt), \
                mock.patch.object(cg, 'callgrind') as instrument:
            code = cg.main(['mock-mine', 'mock-ref', '-O2', 'fib', '--out-root', str(root)])
        instrument.assert_not_called()
        return code, schema.loads((root / 'manifest.json').read_text())

    def test_native_launch_error_survives_secondary_receipt_failure(self):
        for side in ('mine', 'ref'):
            for primary in (OSError, ValueError):
                for fault in ('missing', 'malformed', 'non-object'):
                    with self.subTest(side=side, primary=primary, fault=fault), \
                            tempfile.TemporaryDirectory() as td:
                        code, doc = self.measurement(Path(td), phase='native', side=side,
                                                     fault=fault, primary=primary)
                        entry = doc['results']['fib']
                        self.assertEqual(code, 2)
                        self.assertEqual(entry['status'], 'ERROR')
                        self.assertIn('primary native launch failure', entry['detail'])
                        self.assertEqual(doc['failures']['fib'], entry['detail'])
                        receipt = entry['native'][side]
                        self.assertTrue(receipt['receipt_error'])
                        self.assertNotIn('receipt', receipt)
                        self.assertNotIn('metrics', entry)

    def test_compiler_failure_survives_secondary_receipt_failure(self):
        for side in ('mine', 'ref'):
            for fault in ('missing', 'malformed', 'non-object'):
                with self.subTest(side=side, fault=fault), tempfile.TemporaryDirectory() as td:
                    code, doc = self.measurement(Path(td), phase='compile', side=side, fault=fault)
                    entry = doc['results']['fib']
                    self.assertEqual(code, 2)
                    self.assertIn('compile rc=1', entry['detail'])
                    self.assertIn('primary compiler diagnostic', entry['detail'])
                    self.assertTrue(entry['compilation'][side]['receipt_error'])
                    self.assertNotIn('metrics', entry)

    def test_receipt_failure_without_primary_error_is_not_suppressed(self):
        for content in ('[]', 'null', '42', '"text"', '{not JSON'):
            with self.subTest(content=content), tempfile.TemporaryDirectory() as td:
                prefix = Path(td) / 'record'
                Path(str(prefix) + '.json').write_text(content)
                with self.assertRaises(ValueError):
                    cg.process_receipt(prefix)
                with self.assertRaises(ValueError):
                    cg.retain_process_receipt(prefix)

    def test_missing_evidence_after_success_is_still_fatal(self):
        for side in ('mine', 'ref'):
            for fault in ('missing', 'malformed', 'non-object'):
                with self.subTest(side=side, fault=fault), tempfile.TemporaryDirectory() as td:
                    code, doc = self.measurement(Path(td), phase='native', side=side,
                                                 fault=fault, primary=None)
                    self.assertEqual(code, 2)
                    self.assertIn('fib', doc['failures'])
                    self.assertEqual(doc['results']['fib']['status'], 'ERROR')
                    self.assertNotIn('metrics', doc['results']['fib'])
                    self.assertNotIn('geomean_ir_mine_over_ref', doc)


class ArgumentVectorContract(unittest.TestCase):
    """The documented CLI parses identically on every supported CPython.

    `main` rewrites the third positional (the `MINE REF "OPT [OPT...]"` option
    string) into `--opt=VALUE`, which puts an OPTIONAL in front of the `bench`
    positional.  Plain `parse_args` consumes positionals in the contiguous
    groups the optionals split them into, and `nargs='*'` is satisfied by an
    EMPTY group -- so CPython 3.12.3, which is what Ubuntu 24.04 ships and
    therefore what hosted CI runs, binds `bench` to nothing and rejects every
    bench name as `unrecognized arguments: fib`.  Later 3.12 patches and 3.13
    group them correctly.  That single version split is why PR #730 was green on
    every developer host and red on the runner (4 errors, step "Verify remaining
    fast local contracts"), and `parse_intermixed_args` is what closes it.

    These drive the REAL `main`, never a replica parser: a replica keeps passing
    after the script's parser changes shape, which is how the defect shipped in
    the first place.  Run on an unpatched 3.12 they fail loudly if anyone
    reverts to `parse_args`.
    """

    def manifest_for(self,argv):
        """Run the real `main` over `argv` and return the manifest it wrote.

        `--out-root` is appended unless `argv` already carries it; the literal
        token OUTROOT anywhere in `argv` expands to the temporary directory, so
        a case can place bench names on either side of that option's value.
        """
        def compiler(cmd,opt,src,out,**kw):
            out.write_bytes(b'dummy-not-a-compiler-output');out.chmod(0o755)
            cg.run_recorded([cmd,str(src),'-o',str(out)],180,str(out)+'.compile')
        with tempfile.TemporaryDirectory() as td:
            argv=[td if a=='OUTROOT' else a for a in argv]
            if '--out-root' not in argv:argv=argv+['--out-root',td]
            with mock.patch.object(cg,'compile_program',side_effect=compiler),\
                 mock.patch.object(cg,'tool_identity',return_value={'version':'mock','sha256':'a'*64}),\
                 mock.patch.object(cg,'gcc_include',return_value='-Ifake'),\
                 mock.patch.object(cg,'_run',return_value=result()),\
                 mock.patch.object(cg,'callgrind',return_value=(ev(),None,{'mock':True})):
                self.assertEqual(cg.main(argv),0)
            return schema.loads((Path(td)/'manifest.json').read_text())

    def test_bench_names_after_the_option_string(self):
        # The exact argv shape that was red on the runner.
        doc=self.manifest_for(['mock-mine','mock-ref','-O2','fib'])
        self.assertEqual(doc['opt'],'-O2')
        self.assertEqual(sorted(doc['results']),['fib'])

    def test_bench_names_trailing_another_options_value(self):
        doc=self.manifest_for(['mock-mine','mock-ref','-O2','--out-root','OUTROOT','fib'])
        self.assertEqual(doc['opt'],'-O2')
        self.assertEqual(sorted(doc['results']),['fib'])

    def test_bench_names_after_a_flag_option(self):
        doc=self.manifest_for(['mock-mine','mock-ref','-O2','--heavy','fib'])
        self.assertEqual(sorted(doc['results']),['fib'])
        self.assertTrue(doc['heavy_opt_in'] is False)  # 'fib' is not a heavy bench

    def test_multi_token_option_string_with_several_benches(self):
        doc=self.manifest_for(['mock-mine','mock-ref','-O2 -march=x86-64-v3','fib','nbody'])
        self.assertEqual(doc['opt'],'-O2 -march=x86-64-v3')
        self.assertEqual(doc['opt_tokens'],['-O2','-march=x86-64-v3'])
        self.assertEqual(sorted(doc['results']),['fib','nbody'])

    def test_dash_leading_opt_value_must_be_attached(self):
        # `--opt -O2` used to fail with argparse's "expected one argument",
        # which reads as a missing value and sends the user to the usage text.
        # The attached spelling carries the value; the separated one is refused
        # with the spelling that works.
        with mock.patch.object(sys,'argv',['callgrind_ab.py']), \
                mock.patch('sys.stderr',new_callable=io.StringIO) as err, \
                self.assertRaises(SystemExit) as caught:
            cg.main(['mock-mine','mock-ref','--opt','-O2','fib'])
        self.assertEqual(caught.exception.code,2)
        self.assertIn('write --opt=-O2',err.getvalue())
        doc=self.manifest_for(['mock-mine','mock-ref','--opt=-O2','fib'])
        self.assertEqual(doc['opt'],'-O2')
        self.assertEqual(sorted(doc['results']),['fib'])

    def test_separated_opt_before_another_option_keeps_argparse_message(self):
        # The next token is one of the parser's own options, so the value is
        # missing rather than dash-leading; the hint must not claim otherwise.
        with mock.patch.object(sys,'argv',['callgrind_ab.py']), \
                mock.patch('sys.stderr',new_callable=io.StringIO) as err, \
                self.assertRaises(SystemExit) as caught:
            cg.main(['mock-mine','mock-ref','--opt','--out-root','x','fib'])
        self.assertEqual(caught.exception.code,2)
        self.assertNotIn('write --opt=-O2',err.getvalue())

    def test_vendor_libm_linkage_is_matched_and_visible(self):
        for argv in (['gcc-a','clang-b','-O2','fib'],
                     ['gcc-a','clang-b','-O2 -lm','fib']):
            with self.subTest(argv=argv):
                doc=self.manifest_for(argv)
                self.assertEqual(doc['opt'],'-O2 -lm')
                self.assertEqual(doc['opt_tokens'],['-O2','-lm'])
                self.assertEqual(sorted(doc['results']),['fib'])

    def test_explicit_opt_option_is_not_rewritten(self):
        doc=self.manifest_for(['mock-mine','mock-ref','--opt=-O3','fib'])
        self.assertEqual(doc['opt'],'-O3')
        self.assertEqual(sorted(doc['results']),['fib'])

    def test_benchmark_before_explicit_opt_is_not_swallowed(self):
        for opt in [['--opt=-O2'], ['--opt', '-O2 -fwrapv']]:
            with self.subTest(opt=opt):
                doc=self.manifest_for(['mock-mine','mock-ref','nbody',*opt,'--heavy'])
                self.assertEqual(sorted(doc['results']),['nbody'])
                self.assertEqual(doc['selected'],1)

    def test_bare_double_dash_keeps_its_meaning(self):
        # Hand-rolled argv reordering hoists the `--` away and argparse then
        # reads the following token as an unknown option; the stdlib honours it.
        # `--out-root` must precede the separator: after it, everything is a
        # positional by definition, which is what `--` means.
        doc=self.manifest_for(['mock-mine','mock-ref','-O2','--out-root','OUTROOT','--','fib'])
        self.assertEqual(sorted(doc['results']),['fib'])

    def test_missing_option_string_is_reported_not_swallowed(self):
        # `mine ref --out-root X` omits the required option string; rewriting
        # argv[2] into `--opt=--out-root` would hide that behind a bogus value.
        with mock.patch.object(sys,'argv',['callgrind_ab.py']),self.assertRaises(SystemExit) as caught:
            cg.main(['mock-mine','mock-ref','--out-root','/tmp/lccc-cg-contract'])
        self.assertEqual(caught.exception.code,2)

    def _usage_error(self,argv):
        """Run the real `main` over `argv`; return argparse's exit status."""
        with mock.patch.object(sys,'argv',['callgrind_ab.py']),\
             mock.patch('sys.stderr',new_callable=io.StringIO),\
             self.assertRaises(SystemExit) as caught:
            cg.main(argv)
        return caught.exception.code

    def test_bench_name_in_option_slot_is_not_taken_as_the_option_string(self):
        # `mine ref fib` has no option string. Rewriting `fib` into `--opt=fib`
        # ran the corpus with `fib` as the flags and no benchmark at all.
        self.assertEqual(self._usage_error(['mock-mine','mock-ref','fib','--out-root','/tmp/lccc-cg-contract']),2)

    def test_double_dash_in_option_slot_is_reported_not_crashed(self):
        # `mine ref -- fib` used to become `--opt=--`, and `shlex.split` then
        # received a list and raised AttributeError instead of usage.
        self.assertEqual(self._usage_error(['mock-mine','mock-ref','--','fib','--out-root','/tmp/lccc-cg-contract']),2)

    def test_abbreviated_own_option_in_option_slot_is_not_rewritten(self):
        # `--heav` is an argparse abbreviation of `--heavy`; `mine ref --heav`
        # must report the missing option string, not record `--heav` as opt.
        self.assertEqual(self._usage_error(['mock-mine','mock-ref','--heav','fib','--out-root','/tmp/lccc-cg-contract']),2)

    def test_help_in_option_slot_prints_help(self):
        out=io.StringIO()
        with mock.patch.object(sys,'argv',['callgrind_ab.py']),\
             mock.patch('sys.stdout',out),self.assertRaises(SystemExit) as caught:
            cg.main(['mock-mine','mock-ref','-h'])
        self.assertEqual(caught.exception.code,0)
        self.assertIn('--instrument-timeout',out.getvalue())

    def test_abbreviation_of_own_option_is_honoured_after_explicit_opt(self):
        doc=self.manifest_for(['mock-mine','mock-ref','--opt=-O2','--instr=7','fib'])
        self.assertEqual(doc['opt'],'-O2')
        self.assertEqual(doc['instrument_timeout_s'],7)
        self.assertEqual(sorted(doc['results']),['fib'])

    def test_own_options_is_derived_from_the_parser_not_a_restatement(self):
        # `_OWN_OPTIONS` used to be a hand-written frozenset declared next to
        # main -- a second source of truth.  Add an option to the parser, forget
        # the set, and main rewrites that flag into `--opt=<flag>`, reporting a
        # bogus value instead of the real problem.  Deriving it removes the
        # duplicate; this pins that it really IS derived, by growing a parser
        # and watching the derived set grow with it.
        self.assertEqual(cg._OWN_OPTIONS,cg.long_options(cg.build_parser()))
        grown=cg.build_parser()
        grown.add_argument('--brand-new-flag',action='store_true')
        self.assertIn('--brand-new-flag',cg.long_options(grown))
        self.assertNotIn('--brand-new-flag',cg._OWN_OPTIONS)

    def test_every_own_option_survives_the_option_string_rewrite(self):
        # Behavioural counterpart to the derivation: for each long option the
        # parser defines, `mine ref <opt>` must still be reported as the missing
        # option string it is, rather than rewritten into `--opt=<opt>` and
        # accepted.  A hand-maintained list that dropped one option would let
        # that flag through silently, which is the failure derivation prevents.
        for opt in sorted(cg._OWN_OPTIONS):
            with self.subTest(option=opt):
                want=0 if opt=='--help' else 2
                with mock.patch.object(sys,'argv',['callgrind_ab.py']), \
                        self.assertRaises(SystemExit) as caught:
                    cg.main(['mock-mine','mock-ref',opt])
                self.assertEqual(caught.exception.code,want,
                    f'{opt} was swallowed into --opt= instead of being reported')


class InterspersedCliRatchetTests(unittest.TestCase):
    """A `nargs='*'` positional parsed by plain `parse_args` is a latent red CI.

    argparse consumes positionals in the contiguous groups the optionals split
    them into, and `nargs='*'` is satisfied by an EMPTY group -- so on CPython
    3.12.3, which Ubuntu 24.04 ships and hosted CI therefore runs, one optional
    typed before the star positional makes argparse reject every trailing
    positional as `unrecognized arguments`.  Later 3.12 patches and 3.13 group
    them correctly, which is precisely how PR #730 stayed green on every
    developer host and turned the Test Suite red on the runner.

    `parse_intermixed_args` is the fix, and it is safe for every parser here:
    it refuses only subparsers, REMAINDER and mixed mutually-exclusive groups,
    and this scan asserts none of them are present.  The scripts in KNOWN
    predate the fix and are all invoked optionals-first (verified against
    .github/workflows/ci.yml), so they are recorded as a ratchet that may only
    shrink -- the same shape check_env_test_hygiene.sh uses for its
    environment-read budget.  A NEW offender fails here instead of in CI.
    """

    KNOWN=frozenset((
        'scripts/asmdiff.py','scripts/census_ab.py','scripts/check_conditionals_family.py',
        'scripts/comdat_registration_bench.py','scripts/distill_evex_opcodes.py','scripts/encdiff.py',
        'scripts/gen_encoding_sweep.py','scripts/i686_alu_redteam.py','scripts/peephole_trace_bisect.py',
        'scripts/perf_ab.py','scripts/ra_quality_census.py','scripts/stack_census.py',
        'tests/stress/reduce_ice.py',
    ))

    @staticmethod
    def _is_parser_ctor(node):
        import ast
        if not isinstance(node,ast.Call):return False
        f=node.func
        return ((isinstance(f,ast.Attribute) and f.attr=='ArgumentParser') or
                (isinstance(f,ast.Name) and f.id=='ArgumentParser'))

    def _base_key(self,node,parsers):
        """Resolve what an attribute call is made on, to a stable per-parser key.

        Walks down `a.b.c(...)` to the base expression: a Name that was bound to
        an ArgumentParser, or an anonymous construction site.  Returns None for
        anything else, so an unrelated `x.parse_args()` on a non-parser is not
        mistaken for this parser's.
        """
        import ast
        cur=node
        while isinstance(cur,ast.Attribute):cur=cur.value
        if isinstance(cur,ast.Name):return cur.id if cur.id in parsers else None
        if isinstance(cur,ast.Call):
            return f'anon@{id(cur)}' if self._is_parser_ctor(cur) else None
        return None

    def _tree_offends(self,tree):
        """True when one parser in this tree has a star positional AND a plain parse."""
        import ast
        parsers=set()
        facts={}
        def note(key,what):
            if key is not None:facts.setdefault(key,set()).add(what)
        for node in ast.walk(tree):
            if isinstance(node,ast.Assign) and self._is_parser_ctor(node.value):
                for target in node.targets:
                    if isinstance(target,ast.Name):parsers.add(target.id)
            if self._is_parser_ctor(node):note(f'anon@{id(node)}','exists')
        for node in ast.walk(tree):
            if not (isinstance(node,ast.Call) and isinstance(node.func,ast.Attribute)):continue
            key=self._base_key(node.func,parsers)
            if key is None:continue
            attr=node.func.attr
            if attr=='add_argument':
                for kw in node.keywords:
                    if kw.arg!='nargs':continue
                    if isinstance(kw.value,ast.Constant) and kw.value.value=='*':note(key,'star')
                    if isinstance(kw.value,ast.Attribute) and kw.value.attr in ('REMAINDER','PARSER'):
                        note(key,'incompatible')
                if any(isinstance(a,ast.Constant) and isinstance(a.value,str)
                       and a.value=='*subparsers*' for a in node.args):
                    note(key,'incompatible')
            elif attr=='add_subparsers':note(key,'incompatible')
            elif attr in ('parse_args','parse_known_args'):note(key,'plain')
            elif attr=='parse_intermixed_args':note(key,'intermixed')
        return any({'star','plain'} <= what and not ({'incompatible','intermixed'} & what)
                   for what in facts.values())

    def offenders(self):
        """Files where ONE parser has both a nargs='*' positional and a plain parse.

        The previous scan kept two file-level booleans -- "some add_argument
        somewhere has nargs='*'" and "some call somewhere is named parse_args"
        -- and reported the file when both were true.  That never associated
        them: a file with a star positional on one parser and a plain
        parse_args on an unrelated parser was flagged, and a parser reached
        through an alias was missed.  This resolves the receiver of every call,
        so both facts have to belong to the same object.

        Deliberate limits: a parser passed between functions or rebound
        (`p2 = p1`) is not tracked, and `parents=` inheritance is not resolved.
        Both need real dataflow, and both under-report rather than over-report,
        which the exactness test below surfaces as a KNOWN/found diff.
        """
        import ast
        found=set()
        # Scan owned sources, not ignored build trees or archived baselines.
        sources = subprocess.check_output(
            ['git', 'ls-files', '-z', '--cached', '--others', '--exclude-standard',
             '--', '*.py'], cwd=REPO).decode().split('\0')
        for relpath in sorted(set(sources) - {''}):
            path = REPO / relpath
            if not path.is_file():
                continue
            rel=path.relative_to(REPO).as_posix()
            if rel.startswith('tests/corpus/clang-c/') or '/clang-c/' in rel:continue
            try:tree=ast.parse(path.read_text(),rel)
            except SyntaxError:continue
            if self._tree_offends(tree):found.add(rel)
        return found

    def test_scan_attributes_the_star_positional_to_its_own_parser(self):
        """Precision, pinned with sources rather than claimed in a comment.

        The file-level boolean version of this scan reported the first case as
        an offender -- it saw a star positional and a parse_args in the same
        file and stopped asking whose they were.
        """
        import ast
        unrelated = (
            "import argparse\n"
            "a = argparse.ArgumentParser()\n"
            "a.add_argument('bench', nargs='*')\n"
            "a.parse_intermixed_args()\n"
            "b = argparse.ArgumentParser()\n"
            "b.add_argument('--flag')\n"
            "b.parse_args()\n"
        )
        same_parser = (
            "import argparse\n"
            "a = argparse.ArgumentParser()\n"
            "a.add_argument('bench', nargs='*')\n"
            "a.parse_args()\n"
        )
        intermixed = (
            "import argparse\n"
            "a = argparse.ArgumentParser()\n"
            "a.add_argument('bench', nargs='*')\n"
            "a.parse_intermixed_args()\n"
        )
        subparsers = (
            "import argparse\n"
            "a = argparse.ArgumentParser()\n"
            "a.add_argument('bench', nargs='*')\n"
            "a.add_subparsers()\n"
            "a.parse_args()\n"
        )
        remainder = (
            "import argparse\n"
            "a = argparse.ArgumentParser()\n"
            "a.add_argument('rest', nargs=argparse.REMAINDER)\n"
            "a.add_argument('bench', nargs='*')\n"
            "a.parse_args()\n"
        )
        anonymous = (
            "import argparse\n"
            "argparse.ArgumentParser().add_argument('bench', nargs='*')\n"
        )
        # Distinguishing cases.  The two above are NOT: the old file-level scan
        # suppressed on a global 'intermixed'/'incompatible' flag, so a file
        # containing either read the same under both scans.  These two differ,
        # one in each direction, and are what make this test able to fail.
        star_parser_parsed_elsewhere = (
            "import argparse\n"
            "a = argparse.ArgumentParser()\n"
            "a.add_argument('bench', nargs='*')\n"   # parsed by a caller, not here
            "b = argparse.ArgumentParser()\n"
            "b.add_argument('--flag')\n"
            "b.parse_args()\n"
        )
        offender_beside_a_subparser_file = (
            "import argparse\n"
            "a = argparse.ArgumentParser()\n"
            "a.add_argument('bench', nargs='*')\n"
            "a.parse_args()\n"                        # real offender
            "b = argparse.ArgumentParser()\n"
            "b.add_subparsers()\n"                    # unrelated parser
        )
        cases = [('two unrelated parsers', unrelated, False),
                 ('one parser, plain parse', same_parser, True),
                 ('already interspersed', intermixed, False),
                 ('subparsers make the remedy unsafe', subparsers, False),
                 ('REMAINDER makes the remedy unsafe', remainder, False),
                 ('anonymous construction is not attributed', anonymous, False),
                 # false positive of the old scan: star and plain are real, but
                 # on different parsers
                 ('star positional parsed elsewhere', star_parser_parsed_elsewhere, False),
                 # false negative of the old scan: an unrelated subparser file
                 # globally suppressed a genuine offender
                 ('offender beside an unrelated subparser', offender_beside_a_subparser_file, True)]
        for label, source, expected in cases:
            with self.subTest(case=label):
                self.assertEqual(self._tree_offends(ast.parse(source)), expected)

    def test_no_new_star_positional_parsed_by_plain_parse_args(self):
        found=self.offenders()
        new=sorted(found-self.KNOWN)
        self.assertEqual(new,[],
            'these parse a nargs="*" positional with plain parse_args; use '
            'parse_intermixed_args so an optional before the positional cannot '
            'starve it on CPython 3.12.3 (the hosted runner): '+', '.join(new))

    def test_known_ratchet_is_exact_and_current(self):
        """KNOWN must be a real, current inventory -- not a ceiling with slack.

        The test this replaces ended in `if paid: self.assertTrue(paid)`, which
        is true by construction: `paid` is only evaluated when non-empty, so no
        input could ever fail it.  A ratchet that cannot fail is decoration.
        These can: a stale path means a script was renamed or deleted and the
        entry is claiming an offender that no longer exists, and a cured entry
        means the debt was paid without the ratchet being shrunk.
        """
        found=self.offenders()
        stale=sorted(rel for rel in self.KNOWN if not (REPO/rel).is_file())
        self.assertEqual(stale,[],
            'ratchet entries are not files in the tree; drop them: '+', '.join(stale))
        cured=sorted(self.KNOWN-found)
        self.assertEqual(cured,[],
            'these no longer parse a star positional with plain parse_args; '
            'shrink KNOWN so the ratchet stays tight: '+', '.join(cured))

    def test_no_offender_uses_a_feature_parse_intermixed_args_refuses(self):
        # The remedy must stay applicable: REMAINDER/PARSER/subparsers would make
        # parse_intermixed_args raise TypeError, so the ratchet would be a trap.
        import ast
        for rel in sorted(self.offenders()):
            tree=ast.parse((REPO/rel).read_text(),rel)
            for node in ast.walk(tree):
                if isinstance(node,ast.Call) and isinstance(node.func,ast.Attribute):
                    self.assertNotEqual(node.func.attr,'add_subparsers',rel)
                    for kw in node.keywords:
                        if kw.arg=='nargs' and isinstance(kw.value,ast.Attribute):
                            self.assertNotIn(kw.value.attr,('REMAINDER','PARSER'),rel)


if __name__=='__main__':unittest.main()
