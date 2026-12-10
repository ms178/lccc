#!/usr/bin/env python3
"""Publish content-addressed toolchains on an EXISTING transport tag.

Run only from the opt-in hosted cache job. Archives stay in release assets,
not Git. The resulting lock must be reviewed and committed before restoration.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

REPO = "ms178/lccc"
TAG = "harness-cache-4"


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    output = Path(sys.argv[1]).resolve()
    output.mkdir(parents=True, exist_ok=True)
    # --verify-tag below never creates or moves a Git ref.
    run("gh", "api", f"repos/{REPO}/git/ref/tags/{TAG}")
    rustc = Path(run("rustup", "which", "--toolchain", "1.100.1", "rustc"))
    rust = rustc.parent.parent
    clang = Path(os.environ["LCCC_CLANG_ORACLE_PREFIX"]).resolve()
    assert run(str(rustc), "--version").split()[1] == "1.100.1"
    assert run(str(clang / "bin/clang"), "-dumpversion") == "23.1.7"
    if subprocess.run(["gh", "release", "view", TAG, "--repo", REPO],
                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
        subprocess.run(["gh", "release", "create", TAG, "--verify-tag", "--repo", REPO,
                        "--title", "Hash-verified toolchain cache",
                        "--notes", "Content-addressed toolchain assets. The existing transport tag is unchanged."], check=True)
    lock = {"schema": 1, "repository": REPO, "tag": TAG, "tools": {}}
    for name, version, root, binary, arguments in (
        ("rust", "1.100.1", rust, "bin/rustc", ["--version"]),
        ("clang", "23.1.7", clang, "bin/clang", ["-dumpversion"]),
    ):
        archive = output / f"{name}-{version}.tar.xz"
        if name == 'clang':
            # Reuse the reviewed tag archive verbatim. Repacking an installed
            # prefix would include cache markers or a different root name and
            # silently split the two transports again. A new Clang revision
            # is published by refresh_clang_toolchain_cache.py first.
            from refresh_clang_toolchain_cache import locked_tree
            from restore_agent_toolchain_cache import materialise
            repository = Path(__file__).resolve().parents[1]
            reviewed = json.loads((repository / 'engineering/toolchains/agent-cache-lock.json').read_text())
            cache, entries = locked_tree(reviewed)
            spec = cache['tools']['clang']
            if spec['version'] != version:
                raise ValueError('refresh the reviewed Clang tag before publishing its release asset')
            parts = sum(member.startswith(spec['file'] + '.part') for member in entries)
            materialise(repository, reviewed['tag'], spec['file'], archive, parts)
            if digest(archive) != spec['sha256'] or archive.stat().st_size != spec['size']:
                raise ValueError('reviewed Clang tag archive is corrupt')
        else:
            subprocess.run(["tar", "--sort=name", "--mtime=@0", "--owner=0", "--group=0",
                            "--numeric-owner", "-I", "xz -T1 -6", "-cf", str(archive),
                            "-C", str(root.parent), root.name], check=True)
        sha = digest(archive)
        archive = archive.rename(output / f"{name}-{version}-{sha}.tar.xz")
        assets = json.loads(run("gh", "api", f"repos/{REPO}/releases/tags/{TAG}"))["assets"]
        existing = next((asset for asset in assets if asset["name"] == archive.name), None)
        if existing:
            if existing.get("digest") != f"sha256:{sha}":
                raise RuntimeError(f"refusing unverifiable existing asset {archive.name}")
        else:
            subprocess.run(["gh", "release", "upload", TAG, "--repo", REPO, str(archive)], check=True)
        lock["tools"][name] = {"version": version, "sha256": sha,
            "url": f"https://github.com/{REPO}/releases/download/{TAG}/{archive.name}",
            "binary": binary, "arguments": arguments,
            "identity": run(str(root / binary), *arguments)}
    # Never let an asset's self-reported hash replace a checked-in lock.
    path = output / "toolchain-cache.json"
    path.write_text(json.dumps(lock, indent=2, sort_keys=True) + "\n")
    print(path.read_text())


if __name__ == "__main__":
    main()
