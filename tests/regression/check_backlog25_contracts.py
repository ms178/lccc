#!/usr/bin/env python3
"""Refused semantic attributes and decided artifact options (items 17–23).

Refusal is explicitly not feature implementation. Verify diagnostics, normal
and strict mode, suppression resistance, no output artifact, aliases, GNU/C23
syntax, valid controls, and all built compiler targets. Missing cross binaries
are reported, never described as a cross-target pass.
"""
from __future__ import annotations
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
ATTRS = {
    17: ("strub", 'int ATTR f(int x) { return x+1; }'),
    18: ("hardbool", 'typedef unsigned char B ATTR; B b=1;'),
    19: ("ms_hook_prologue", 'int ATTR f(int x) { return x+1; }'),
    20: ("musttail", 'int g(int); int f(int x) { ATTR return g(x); }'),
}
OPTIONS = {
    21: ("fstack-reuse", ("all", "named_vars", "none")),
    22: ("fzero-init-padding-bits", ("standard", "unions", "all")),
    23: ("fvtable-verify", ("std", "preinit")),
}


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--lccc", default=str(ROOT / "target/fastbuild/lccc"))
    p.add_argument("--json", type=Path)
    p.add_argument("--require-cross", action="store_true")
    args = p.parse_args()
    lccc = Path(args.lccc).resolve()
    targets = [("x86_64", lccc, []), ("i686", lccc, ["-m32"])]
    missing = []
    for name, binary in (("aarch64", "lccc-arm"), ("riscv64", "lccc-riscv")):
        path = lccc.with_name(binary)
        if path.is_file():
            targets.append((name, path, []))
        else:
            missing.append(name)
    if args.require_cross and missing:
        raise SystemExit(f"missing required cross compilers: {missing}")
    rows = []
    with tempfile.TemporaryDirectory(prefix="lccc-backlog25-contracts-") as td:
        source = Path(td) / "probe.c"
        artifact = Path(td) / "probe.s"
        for target, cc, target_flags in targets:
            for strict in (False, True):
                env = dict(os.environ, LC_ALL="C")
                env.pop("LCCC_STRICT_OPTIONS", None)
                if strict:
                    env["LCCC_STRICT_OPTIONS"] = "1"

                def probe(item, name, text, flags, message=None, silent=False):
                    source.write_text(text + "\n")
                    artifact.unlink(missing_ok=True)
                    result = subprocess.run([str(cc), "-std=gnu23", *target_flags, *flags,
                                             "-S", str(source), "-o", str(artifact)],
                                            capture_output=True, text=True, env=env, timeout=20)
                    if message is None:
                        ok = result.returncode == 0 and artifact.is_file()
                        if silent:
                            ok &= not result.stderr
                    else:
                        ok = result.returncode != 0 and not artifact.exists()
                        ok &= message in result.stderr and "tolerated" not in result.stderr
                    rows.append(dict(item=item, name=name, target=target, strict=strict,
                                     passed=bool(ok), exit=result.returncode, stderr=result.stderr,
                                     artifact=artifact.exists()))

                for item, (attr, template) in ATTRS.items():
                    arg = "(0,1)" if attr == "hardbool" else ""
                    for spelling in (attr, "__" + attr + "__"):
                        for form in ("__attribute__((ATTR))", "[[gnu::ATTR]]"):
                            text = template.replace("ATTR", form.replace("ATTR", spelling + arg))
                            for flags in ([], ["-w"], ["-Wno-attributes"], ["-Werror=attributes"]):
                                probe(item, attr + "-" + form + "-" + spelling + " " + " ".join(flags),
                                      text, flags, f"'{attr}' attribute is not supported")
                    probe(item, attr + "-ordinary-control", template.replace("ATTR", ""), [], silent=True)
                for item, (option, values) in OPTIONS.items():
                    for value in values:
                        flag = f"-{option}={value}"
                        probe(item, flag, "int f(int x){return x+1;}", [flag], flag + ":")
                    for value in ("", "invalid", "-1", "ALL"):
                        flag = f"-{option}={value}"
                        probe(item, flag, "int f(int x){return x+1;}", [flag], "invalid argument in " + flag)
                    flag = "-" + option
                    probe(item, flag, "int f(int x){return x+1;}", [flag], flag + " requires an argument")
                probe(23, "disabled-vtable-verification", "int f(int x){return x+1;}",
                      ["-fvtable-verify=none"], silent=True)
                probe(23, "unrelated-option-control", "int f(int x){return x+1;}", [], silent=True)
                # An accepted compatibility disable is an artifact contract,
                # not just a clean command line: compare complete ELF objects.
                object_file = Path(td) / "probe.o"
                object_images = []
                statuses = []
                errors = []
                for flags in ([], ["-fvtable-verify=none"]):
                    object_file.unlink(missing_ok=True)
                    result = subprocess.run([str(cc), *target_flags, *flags, "-c", str(source), "-o", str(object_file)],
                                            capture_output=True, text=True, env=env, timeout=20)
                    statuses.append(result.returncode)
                    errors.append(result.stderr)
                    object_images.append(object_file.read_bytes() if object_file.exists() else None)
                ok = statuses == [0, 0] and errors == ["", ""]
                ok &= object_images[0] is not None and object_images[0] == object_images[1]
                rows.append(dict(item=23, name="disabled-vtable-ELF-identity", target=target, strict=strict,
                                 passed=bool(ok), exit=statuses, stderr=errors,
                                 hashes=[hashlib.sha256(image).hexdigest() if image else None for image in object_images]))
    failed = [r for r in rows if not r["passed"]]
    report = dict(lccc_sha256=hashlib.sha256(lccc.read_bytes()).hexdigest(),
                  targets=[t[0] for t in targets], missing_targets=missing,
                  rows=rows, failures=len(failed))
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, indent=2) + "\n")
    for row in failed:
        print("FAIL", row)
    print(f"backlog25 semantic contracts: {len(rows)-len(failed)}/{len(rows)} passed; missing targets={missing}")
    return bool(failed)


if __name__ == "__main__":
    raise SystemExit(main())
