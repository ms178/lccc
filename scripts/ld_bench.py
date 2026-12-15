#!/usr/bin/env python3
"""ld_bench.py -- reproducible link-time benchmark for lccc-ld vs its peers.

Why this exists: everything else in the tree measures either the *compiler*
(codegen oracles, `bench_*`) or the linker's *structure*
(`ld_feature_census.py`).  Nothing measured how long a link takes, so every
link-performance claim lived in a session log and was unreproducible a week
later.  This script makes one such claim reproducible.

What it does, per link configuration:

  * links the *same* object set with every named linker, using the same
    explicit command line (never a compiler driver, so a driver cannot
    inject different CRT objects or flags per linker),
  * times each link twice over: as wall clock and as the child's CPU time
    (user + sys), pinned to one CPU when `taskset` is available.  On a shared
    or oversubscribed host wall clock drifts by tens of percent between
    identical binaries; CPU time does not, but it does *understate* a
    multi-threaded or I/O-bound linker (mold spends most of its wall time in
    the kernel/page cache and reports a tiny CPU figure).  Both are printed
    so neither number can be quoted alone by accident,
  * rotates linker order each round so every linker occupies each timing
    position when there are enough repetitions; slow drift (thermal,
    page-cache, co-tenant load) therefore cannot consistently favour the
    linker listed first. It reports the *minimum* (cleanest sample) next to
    the median,
  * hashes every output and reports which linkers produced byte-identical
    images, so a speed difference can never be bought with a different
    artefact without the table saying so.

Usage:
  scripts/ld_bench.py run CORPUS_DIR --linker lccc=/path/to/lccc-ld   \\
      --linker lld=$(command -v ld.lld) --linker mold=$(command -v mold) \\
      --linker bfd=$(command -v ld)

  scripts/ld_bench.py gen /tmp/corpus      # 102-object ICF scale corpus
  scripts/ld_bench.py --help

The corpus generator is `scripts/icf_scale_corpus.py` (deterministic, seeded),
so `gen` + `run` reproduces the 100,203-symbol workload the linker backlog
cites (LB-40).

Exit status: 0 when every selected linker ran and produced an image, 1 when
any failed.  Image identity is *reported*, not gated: different linkers
legitimately lay the same objects out differently (lccc-ld's base address,
lld's section ordering), and the point of the column is to make sure a speed
claim is never bought with a different artefact unnoticed.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GEN = os.path.join(REPO, "scripts", "icf_scale_corpus.py")

# The reference x86-64 PIE command line: explicit CRT objects, explicit libc,
# no linker-script magic.  A linker is a *linker*; asking it through a
# compiler driver would time the driver too.
DEFAULT_LINK = [
    "-o", "{out}",
    "-m", "elf_x86_64",
    "--dynamic-linker", "/lib64/ld-linux-x86-64.so.2",
    "-L/usr/lib/x86_64-linux-gnu",
    "-lc",
    "/usr/lib/x86_64-linux-gnu/Scrt1.o",
    "/usr/lib/x86_64-linux-gnu/crti.o",
    "/usr/lib/gcc/x86_64-linux-gnu/12/crtbeginS.o",
    "/usr/lib/gcc/x86_64-linux-gnu/12/crtendS.o",
    "/usr/lib/x86_64-linux-gnu/crtn.o",
    "-pie",
    "--no-gc-sections",
]


def corpus_objects(corpus_dir):
    """Every `.o` in `corpus_dir`, sorted: object order is part of the test."""
    names = sorted(n for n in os.listdir(corpus_dir) if n.endswith(".o"))
    if not names:
        raise SystemExit("no .o files in %s (run `ld_bench.py gen` first)" % corpus_dir)
    return [os.path.join(corpus_dir, n) for n in names]


def timed(argv):
    """Run `argv`; return ((cpu_seconds, wall_seconds), returncode)."""
    wall0 = time.perf_counter()
    usage_before = _child_times()
    proc = subprocess.run(argv, capture_output=True)
    wall = time.perf_counter() - wall0
    usage_after = _child_times()
    cpu = (usage_after[0] - usage_before[0]) + (usage_after[1] - usage_before[1])
    return (max(cpu, 0.0), wall), proc.returncode


def _child_times():
    try:
        import resource
    except ImportError:  # pragma: no cover - POSIX only in practice
        return (0.0, 0.0)
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return (usage.ru_utime, usage.ru_stime)


def pin(prefix="0"):
    """`taskset` prefix for one CPU, or an empty prefix when unavailable."""
    exe = shutil.which("taskset")
    return [exe, "-c", prefix] if exe else []


def summarize(samples):
    """(min, median) of a non-empty sample list, in seconds."""
    if not samples:
        raise ValueError("no samples")
    ordered = sorted(samples)
    return ordered[0], statistics.median(ordered)


def build_argv(linker_path, objs, out, link_args):
    return [linker_path] + [a.format(out=out) for a in link_args] + objs


def run_once(linker_path, objs, out, link_args):
    argv = pin() + build_argv(linker_path, objs, out, link_args)
    return timed(argv)


def round_robin_order(linkers, round_index):
    """Rotate the linker order so every build gets each timing position."""
    if not linkers:
        return []
    first = round_index % len(linkers)
    return linkers[first:] + linkers[:first]


def hash_file(path):
    import hashlib

    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def cmd_run(argv):
    parser = argparse.ArgumentParser(prog="ld_bench.py run")
    parser.add_argument("corpus", help="directory of .o files to link")
    parser.add_argument(
        "--linker",
        action="append",
        default=[],
        metavar="NAME=PATH",
        help="a linker to time (repeatable); the first one is the reference",
    )
    parser.add_argument("--reps", type=int, default=11, help="samples per linker")
    parser.add_argument("--json", help="write the full result table here")
    parser.add_argument(
        "--args",
        help="override the link arguments as one shell-ish word list "
        "(no quoting; split on whitespace)",
    )
    args = parser.parse_args(argv)

    if not args.linker:
        parser.error("--linker NAME=PATH is required (at least one)")
    linkers = []
    for spec in args.linker:
        name, sep, path = spec.partition("=")
        if not sep or not name or not path:
            parser.error("--linker wants NAME=PATH, got %r" % spec)
        if not os.path.exists(path):
            parser.error("linker %r not found at %s" % (name, path))
        linkers.append((name, path))

    link_args = args.args.split() if args.args else list(DEFAULT_LINK)
    objs = corpus_objects(args.corpus)
    tmpdir = os.path.join(args.corpus, ".ld_bench")
    os.makedirs(tmpdir, exist_ok=True)

    samples = {name: ([], []) for name, _ in linkers}  # (cpu, wall)
    outputs = {}
    failures = {}
    # Rotate the order each round so host drift does not consistently favour
    # whichever linker was listed first or last. Each linker samples every
    # timing position when the run has at least len(linkers) rounds.
    for round_index in range(args.reps):
        for name, path in round_robin_order(linkers, round_index):
            out = os.path.join(tmpdir, "out." + name)
            (cpu, wall), code = run_once(path, objs, out, link_args)
            if code != 0:
                failures[name] = code
                samples[name] = ([], [])
                break
            samples[name][0].append(cpu)
            samples[name][1].append(wall)
            outputs[name] = out
        if failures:
            break

    ref_name = linkers[0][0]
    ref_hash = hash_file(outputs[ref_name]) if ref_name in outputs else None
    ref_wall = summarize(samples[ref_name][1])[0] if samples[ref_name][1] else None
    table = []
    print()
    print("%-8s %9s %9s %9s %9s %8s  %s"
          % ("linker", "CPU min", "CPU med", "wall min", "wall med", "vs ref", "image"))
    for name, _ in linkers:
        if name in failures:
            print("%-8s %9s %9s %9s %9s %8s  LINK FAILED (exit %d)"
                  % (name, "-", "-", "-", "-", "-", failures[name]))
            table.append({"linker": name, "failed": failures[name]})
            continue
        cpu_lo, cpu_med = summarize(samples[name][0])
        wall_lo, wall_med = summarize(samples[name][1])
        digest = hash_file(outputs[name])
        same = "identical" if digest == ref_hash else "DIFFERS " + digest[:12]
        ratio = "-" if not ref_wall else "%.2fx" % (wall_lo / ref_wall)
        print("%-8s %7.1f ms %7.1f ms %7.1f ms %7.1f ms %8s  %s"
              % (name, cpu_lo * 1000, cpu_med * 1000,
                 wall_lo * 1000, wall_med * 1000, ratio, same))
        table.append({
            "linker": name,
            "min_cpu_ms": round(cpu_lo * 1000, 3),
            "median_cpu_ms": round(cpu_med * 1000, 3),
            "min_wall_ms": round(wall_lo * 1000, 3),
            "median_wall_ms": round(wall_med * 1000, 3),
            "cpu_samples_ms": [round(s * 1000, 3) for s in samples[name][0]],
            "wall_samples_ms": [round(s * 1000, 3) for s in samples[name][1]],
            "sha256": digest,
            "identical_to_ref": digest == ref_hash,
        })
    print()
    print("`vs ref` is min wall clock against the first --linker; CPU min is the")
    print("drift-free number for single-threaded linkers, wall min for the rest.")

    if args.json:
        with open(args.json, "w") as f:
            json.dump(
                {
                    "corpus": os.path.abspath(args.corpus),
                    "objects": len(objs),
                    "reps": args.reps,
                    "reference": ref_name,
                    "link_args": link_args,
                    "results": table,
                },
                f,
                indent=2,
            )
            f.write("\n")

    return 0 if not failures else 1


def cmd_gen(argv):
    parser = argparse.ArgumentParser(prog="ld_bench.py gen")
    parser.add_argument("dir", help="directory to generate the corpus into")
    args = parser.parse_args(argv)
    return subprocess.run([sys.executable, GEN, "gen", args.dir]).returncode


def main(argv):
    if len(argv) < 2 or argv[1] in ("-h", "--help"):
        print(__doc__)
        return 0 if len(argv) >= 2 else 1
    command = argv[1]
    if command == "run":
        return cmd_run(argv[2:])
    if command == "gen":
        return cmd_gen(argv[2:])
    print("unknown command %r\n" % command)
    print(__doc__)
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
