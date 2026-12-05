"""The sharded benchmark lane must be a partition of the registry.

`bench.yml` runs the corpus in shards so its wall clock is the slowest shard
instead of the sum of every kernel.  Two silent failures follow from that:

* a kernel that appears in no shard is simply never measured -- the merged
  report still looks complete, because every shard finished;
* a kernel in two shards is measured twice, which costs runner time and (worse)
  makes a merged report ambiguous, since `merge_reports` refuses duplicates and
  the pipeline would only fail at the very end.

The registry (`tests.benchmark.run_benchmarks.BENCHMARKS`) is the source of
truth for what the "complete" corpus is, so the partition is checked against
it directly rather than against a second list that could drift.
"""

from __future__ import annotations

import shlex
import sys
import unittest
from pathlib import Path

try:
    import yaml
except ModuleNotFoundError as exc:  # pragma: no cover - host dependency
    # CI installs python3-yaml (scripts/ci_ubuntu_chroot.sh PACKAGES), so this
    # only fires on a developer box.  Importing the workflow contracts without a
    # parser is impossible, and failing during collection reports the missing
    # package as an unrelated test error; a skip states the real cause once.
    raise unittest.SkipTest(
        "PyYAML is required to read the CI workflow contracts "
        "(install python3-yaml, or `pip install pyyaml`)"
    ) from exc

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

from tests.benchmark.run_benchmarks import BENCHMARKS  # noqa: E402

CI = ROOT / ".github/workflows/ci.yml"
BENCH = "./.github/workflows/bench.yml"


def shard_inputs(document: dict) -> list[dict]:
    """`with:` blocks of every job that calls the benchmark workflow."""
    return [job["with"] for job in document["jobs"].values()
            if job.get("uses") == BENCH]


class BenchmarkShardPlan(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.document = yaml.safe_load(CI.read_text())
        cls.shards = shard_inputs(cls.document)
        # The CI workflow intentionally shards the bounded canonical set.
        # Larger workloads stay explicit outside this partition. Some run
        # in the separate mandatory exact-trio ROI job, checked below; they
        # are not silently dropped or duplicated into the generic shards.
        cls.registry = [benchmark.name for benchmark in BENCHMARKS if benchmark.ci_sharded]
        cls.unsharded = [benchmark.name for benchmark in BENCHMARKS if not benchmark.ci_sharded]

    def test_the_lane_is_sharded(self) -> None:
        self.assertGreaterEqual(len(self.shards), 2,
                                "the benchmark lane is no longer sharded")

    def test_unsharded_workloads_are_an_explicit_fixed_set(self) -> None:
        self.assertEqual(
            self.unsharded,
            [
                # AVX-only stress workload: measured explicitly with its registered
                # -mavx2 flag, not part of the bounded generic CI shard partition.
                "avx_fp_private",
                "zlib_ng_crc32_combine",
                # Separate longer-duration controls in the exact-trio job.
                "zlib_ng_compare256_scaled",
                "lz4_compress_scaled",
                "gzip_longest_match",
                "linux_list_sort",
                "zstd_double_fast",
                "gzip_crc32_slice8",
                "zlib_ng_slide_hash",
                "expat_utf8_content",
                "sqlite_vdbe_serial",
                "sqlite_vdbe_serial_scaled",
                "linux_xxhash64",
                "glibc_dl_hash",
            ],
            "changing CI shard membership requires an explicit workflow review",
        )

    def test_roi_duration_controls_keep_originals_and_run_with_the_exact_trio(self) -> None:
        workflow = yaml.safe_load((ROOT / '.github/workflows/ipa-lrs.yml').read_text())
        commands = []
        for job in workflow['jobs'].values():
            for step in job.get('steps', []):
                body = step.get('run') or ''
                if 'tests/benchmark/run_benchmarks.py' in body:
                    self.assertNotIn('if', step, 'ROI measurement must run on the green path')
                    self.assertFalse(step.get('continue-on-error'), 'ROI failure must fail the job')
                    commands.append(shlex.split(body.replace('\\\n', ' ')))
        self.assertEqual(len(commands), 1, 'exactly one full ROI measurement invocation')
        command, = commands
        self.assertEqual(command[:2], ['python3', 'tests/benchmark/run_benchmarks.py'])
        expected = {
            'zlib_ng_compare256', 'zlib_ng_huffman_heap', 'gzip_longest_match',
            'lz4_compress', 'expat_xml_scan', 'sqlite_vdbe_serial',
            'zlib_ng_compare256_scaled', 'lz4_compress_scaled', 'sqlite_vdbe_serial_scaled',
        }
        self.assertEqual(command.count('--only'), 1)
        selected = command[command.index('--only') + 1].split(',')
        self.assertEqual(set(selected), expected)
        self.assertEqual(len(selected), len(expected), 'no duplicated workload')
        for option, value in {
            '--compilers': 'lccc,gcc,clang,icx', '--lccc': 'target/fastbuild/lccc',
            '--gcc': 'gcc-16', '--clang': '$HOME/.cache/lccc/llvm-oracle-23.1.7/bin/clang',
            '--icx': '$LCCC_ICX_BIN', '--reps': '9', '--json': 'target/library-roi-controls.json',
        }.items():
            self.assertEqual(command.count(option), 1, option)
            self.assertEqual(command[command.index(option) + 1], value, option)
        self.assertEqual(command.count('--strict'), 1)
        self.assertEqual(len(command), 2 + 2 * 8 + 1, 'no skip-perf or unreviewed flag')

    def test_shards_partition_the_registry(self) -> None:
        owned: dict[str, str] = {}
        for shard in self.shards:
            names = [name.strip() for name in shard["only"].split(",") if name.strip()]
            self.assertTrue(names, f"shard {shard['shard']} owns no kernel")
            for name in names:
                self.assertNotIn(name, owned,
                                 f"{name!r} is in shards {owned.get(name)} and {shard['shard']}")
                owned[name] = shard["shard"]
        self.assertEqual(sorted(owned), sorted(self.registry),
                         "the shards must cover exactly the registry")
        self.assertEqual(len(set(owned.values())), len(self.shards))

    def test_every_shard_reports_to_a_distinct_artifact(self) -> None:
        artifacts = [shard["artifact"] for shard in self.shards]
        self.assertEqual(len(set(artifacts)), len(artifacts))
        reports = [shard["report"] for shard in self.shards]
        self.assertEqual(len(set(reports)), len(reports))

    def test_exactly_one_shard_runs_the_static_gates(self) -> None:
        # The fib/codegen gates are cheap but not free, and they measure the
        # same six golden workloads regardless of shard: running them in every
        # shard is duplicated work with no extra coverage.
        flag = [bool(shard.get("gate_steps")) for shard in self.shards]
        self.assertEqual(sum(flag), 1, f"gate_steps set in {sum(flag)} shards")

    def test_all_shards_use_the_pinned_gcc_for_timing(self) -> None:
        workflow = ROOT / BENCH
        steps = yaml.safe_load(workflow.read_text())["jobs"]["benchmark"]["steps"]
        bodies = [[line.strip() for line in (step.get("run") or "").splitlines()]
                  for step in steps]
        order = []
        for command in (
            "bash scripts/ci_provision_toolchain.sh",
            "bash scripts/ci_install_gcc_oracle.sh --version 16.2",
            "bash scripts/ci_verify_oracles.sh --gcc-version 16.2",
            "python3 .github/scripts/ci-bench.py",
        ):
            matches = [i for i, body in enumerate(bodies)
                       if any(line == command or line.startswith(command + " ") for line in body)]
            self.assertEqual(len(matches), 1, f"missing or duplicate step: {command}")
            i, = matches
            self.assertNotIn("if", steps[i], f"not all shards run {command}")
            self.assertFalse(steps[i].get("continue-on-error"), f"failures masked: {command}")
            order.append(i)
        self.assertEqual(order, sorted(set(order)), "the oracle must be installed and verified before timing")
        self.assertIn("--gcc gcc-16 \\", bodies[order[-1]])

    def test_the_merge_job_depends_on_every_shard(self) -> None:
        merge = next((job for job in self.document["jobs"].values()
                      if (job.get("name") or "").startswith("Complete benchmark corpus")),
                     None)
        self.assertIsNotNone(merge, "no merge job publishes the complete corpus")
        needs = set(merge.get("needs") or [])
        self.assertEqual(len(needs), len(self.shards),
                         f"merge needs {sorted(needs)} but there are {len(self.shards)} shards")
        self.assertIn("--merge", "\n".join(step.get("run") or "" for step in merge["steps"]))
        publish = [step for step in merge["steps"]
                   if (step.get("with") or {}).get("name") == "benchmark-results"]
        self.assertTrue(publish, "the merged report must publish as `benchmark-results`")


if __name__ == "__main__":
    unittest.main()
