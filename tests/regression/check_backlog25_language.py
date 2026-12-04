#!/usr/bin/env python3
"""Revision boundaries and configured-target queries (backlog delivery 1–4, 25).

Fresh GCC 16.2 verdicts, inverse/negative controls, preprocessing token effects,
include provenance and architecture query checks. --lccc can name the saved
pre-change compiler: the same assertions then fail (mutation/baseline check).
This is not a claim of whole-language conformance.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
MODES = ("c89", "gnu89", "c99", "gnu99", "c11", "gnu11", "c17", "gnu17", "c23", "gnu23")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lccc", default=str(ROOT / "target/fastbuild/lccc"))
    parser.add_argument("--gcc", default="gcc-16")
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    env = dict(os.environ, LC_ALL="C")
    env.pop("LCCC_STRICT_OPTIONS", None)
    rows: list[dict] = []

    def run(cc, flags, source, cwd):
        return subprocess.run([cc, *flags, "-x", "c", "-"], input=source, text=True,
                              capture_output=True, cwd=cwd, env=env, timeout=20)

    version = subprocess.check_output([args.gcc, "-dumpfullversion"], text=True).strip()
    if not re.fullmatch(r"16\.2(?:\.\d+)?", version):
        raise SystemExit(f"need GCC 16.2, got {version!r}")
    lccc = str(Path(args.lccc).resolve())

    def record(item, name, std, ok, current, oracle=None):
        rows.append(dict(item=item, name=name, mode=std, passed=ok,
                         lccc=dict(exit=current.returncode, stdout=current.stdout,
                                   stderr=current.stderr),
                         gcc=None if oracle is None else dict(exit=oracle.returncode,
                                                              stdout=oracle.stdout,
                                                              stderr=oracle.stderr)))

    # The modern modes are inverse controls, not just more positive cases.
    cases = [
        (1, "inline-function", "inline int f(void){return 1;}", lambda s: s != "c89"),
        (1, "inline-identifier", "int inline=3; int f(void){return inline;}", lambda s: s == "c89"),
        (1, "inline-empty-declaration", "int inline;", lambda s: s == "c89"),
        (1, "reserved-inline", "__inline__ int f(void){return 1;}", lambda _: True),
        (2, "restrict-parameter", "int f(int *restrict p){return *p;}", lambda s: s not in ("c89", "gnu89")),
        (2, "restrict-identifier", "int restrict=3; int f(void){return restrict;}", lambda s: s in ("c89", "gnu89")),
        (2, "reserved-restrict", "int f(int *__restrict__ p){return *p;}", lambda _: True),
        (3, "u8-string", 'const char *p=u8"x";', lambda s: s not in ("c89", "gnu89", "c99")),
        (3, "utf16-string", 'const void *p=u"x";', lambda s: s not in ("c89", "gnu89", "c99")),
        (3, "utf32-string", 'const void *p=U"x";', lambda s: s not in ("c89", "gnu89", "c99")),
        (3, "wide-string", 'const void *p=L"x";', lambda _: True),
        (3, "utf8-character", "int x=u8'A';", lambda s: s in ("c23", "gnu23")),
        (3, "utf16-character", "int x=u'A';", lambda s: s not in ("c89", "gnu89", "c99")),
        (3, "utf32-character", "int x=U'A';", lambda s: s not in ("c89", "gnu89", "c99")),
        (4, "line-comment", "int x; // comment\n", lambda s: s != "c89"),
        (4, "comment-only-eof", "// comment", lambda s: s != "c89"),
        (4, "comment-in-string", 'const char *p="// not a comment";', lambda _: True),
        (4, "comment-in-block", "/* // not a line comment */ int x;", lambda _: True),
        (4, "inactive-comment", "#if 0\n// skipped\n#endif\nint x;", lambda _: True),
        (4, "phase2-comment", "int x; /\\\n/ comment\n", lambda s: s != "c89"),
        (4, "macro-argument-comment", "#define F(x) x\nint x=F(\n// comment\n3);", lambda s: s != "c89"),
        (4, "unused-directive-slashes", "#define F // not a C90 comment\nint x;", lambda _: True),
        (4, "conditional-slashes", "#if 1 // comment\nint x;\n#endif", lambda s: s != "c89"),
    ]
    with tempfile.TemporaryDirectory(prefix="lccc-backlog25-language-") as td:
        for item, name, source, accepted in cases:
            for std in MODES:
                flags = ["-std=" + std, "-fsyntax-only"]
                current, oracle = [run(cc, flags, source, td) for cc in (lccc, args.gcc)]
                want = accepted(std)
                ok = (current.returncode == 0) == want == (oracle.returncode == 0)
                if item == 4 and std == "c89" and name not in ("conditional-slashes",) and not want:
                    ok &= "C++ style comments are not allowed in ISO C90" in current.stderr
                record(item, name, std, ok, current, oracle)

        # Actual preprocessing effects catch a lexer-only repair: identifiers
        # must expand in the old modes, and must NOT expand as modern prefixes.
        for std in MODES:
            unicode = std not in ("c89", "gnu89", "c99")
            for prefix in ("u8", "u", "U"):
                for name, source in (
                    ("prefix-macro", f'#define {prefix} "prefix"\n{prefix}"x"\n'),
                    ("prefix-parameter", f'#define F({prefix}) {prefix}"x"\nF("prefix")\n'),
                ):
                    current, oracle = [run(cc, ["-std=" + std, "-E", "-P"], source, td)
                                       for cc in (lccc, args.gcc)]
                    expected = prefix + '"x"' if unicode else '"prefix""x"'
                    normalize = lambda output: re.sub(r"\s+", "", output)
                    ok = current.returncode == oracle.returncode == 0
                    ok &= normalize(current.stdout) == normalize(oracle.stdout) == expected
                    record(3, name + "-" + prefix, std, ok, current, oracle)
            source = '#define CAT(a,b) a ## b\nCAT(u8,"x")\n'
            current, oracle = [run(cc, ["-std=" + std, "-E", "-P"], source, td)
                               for cc in (lccc, args.gcc)]
            # Pasting must form one pp-token; GCC refuses an old-dialect pair.
            record(3, "prefix-token-paste", std,
                   (current.returncode == 0) == unicode == (oracle.returncode == 0),
                   current, oracle)

        (Path(td) / "local.h").write_text("int header; // in included source\n")
        for flags, name, source, expect in (
            ([], "include", '#include "local.h"\nint x;\n', False),
            (["-isystem", td], "system-include", '#include <local.h>\nint x;\n', True),
            ([], "line-provenance", '#line 90 "virtual.c"\nint x; // c\n', False),
            ([], "once-per-file", "int x; // one\nint y; // two\n", False),
        ):
            current, oracle = [run(cc, ["-std=c89", "-E", "-P", *flags], source, td)
                               for cc in (lccc, args.gcc)]
            ok = (current.returncode == 0) == expect == (oracle.returncode == 0)
            if name == "line-provenance":
                ok &= "virtual.c:90:8:" in current.stderr
            if name == "once-per-file":
                ok &= current.stderr.count("C++ style comments") == 1
            record(4, name, "c89", ok, current, oracle)

        # A macro cannot select the language; the actual -std switch does.
        source = '#undef __STDC_VERSION__\n#define __STDC_VERSION__ 201112L\nconst char *p=u8"x";'
        current, oracle = [run(cc, ["-std=c89", "-fsyntax-only"], source, td)
                           for cc in (lccc, args.gcc)]
        record(3, "macro-is-not-language-state", "c89",
               current.returncode != 0 and oracle.returncode != 0, current, oracle)

    def query(cc, flags):
        return subprocess.run([cc, *flags], capture_output=True, text=True,
                              env=env, timeout=20)

    configured = query(lccc, ["-dumpmachine"])
    gcc_configured = query(args.gcc, ["-dumpmachine"])
    for flags in (("-m32", "-dumpmachine"), ("-dumpmachine", "-m32"),
                  ("-m16", "-dumpmachine"), ("-m32", "-m64", "-dumpmachine")):
        current, oracle = query(lccc, flags), query(args.gcc, flags)
        ok = current.returncode == oracle.returncode == 0
        ok &= current.stdout == configured.stdout and oracle.stdout == gcc_configured.stdout
        record(25, " ".join(flags), "configured", ok, current, oracle)
    for flags, expected in (
        (("-m32", "-print-multiarch"), "i386-linux-gnu\n"),
        (("-print-multi-directory", "-m32"), "32\n"),
        (("-m32", "-m64", "-print-multi-directory"), ".\n"),
    ):
        current, oracle = query(lccc, flags), query(args.gcc, flags)
        record(25, " ".join(flags), "active",
               current.returncode == oracle.returncode == 0
               and current.stdout == oracle.stdout == expected, current, oracle)

    failures = [row for row in rows if not row["passed"]]
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(dict(gcc_version=version,
            lccc_sha256=hashlib.sha256(Path(lccc).read_bytes()).hexdigest(),
            rows=rows, failures=len(failures)), indent=2) + "\n")
    for row in failures:
        print(f"FAIL item {row['item']} {row['name']} [{row['mode']}]: {row['lccc']} GCC={row['gcc']}")
    print(f"backlog25 language/query: {len(rows) - len(failures)}/{len(rows)} passed")
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
