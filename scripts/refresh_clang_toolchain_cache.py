#!/usr/bin/env python3
"""Refresh only Clang in both reviewed transports; reuse other pinned tag blobs.

Run in the opt-in hosted publisher. The old tag/tree/CACHE.json must match the
checked-in lock before any compiler executes. New bytes come from the official
SHA-pinned LLVM archive and pass the slice's Clang/LLD/sanitizer probes. One
reproducible archive supplies BOTH the content-addressed release and fresh
immutable tag. No branch is created or changed; existing tags are never moved.
"""
from __future__ import annotations

import argparse
import copy
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

import restore_llvm_oracle_slice as llvm

ROOT = Path(__file__).resolve().parents[1]
REPO = 'ms178/lccc'
RELEASE = 'harness-cache-4'
PART_SIZE = 90 * 1024 * 1024


def git(*args: str, data: bytes | None = None) -> bytes:
    return subprocess.check_output(['git', '-C', str(ROOT), *args], input=data)


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def locked_tree(lock: dict) -> tuple[dict, dict[str, str]]:
    """An exact old tree is reusable, not a remote manifest's self-signed hash."""
    tag = lock['tag']
    git('fetch', '--no-tags', 'origin', f'refs/tags/{tag}:refs/tags/{tag}')
    for suffix, key in (('', 'tag_sha'), ('^{commit}', 'commit_sha'), ('^{tree}', 'tree_sha')):
        if git('rev-parse', f'refs/tags/{tag}{suffix}').decode().strip() != lock[key]:
            raise ValueError(f'old cache {key} differs from reviewed lock')
    raw = git('show', f'{lock["tree_sha"]}:CACHE.json.part00')
    if sha(raw) != lock['cache_json_sha256']:
        raise ValueError('old CACHE.json digest differs from reviewed lock')
    cache = json.loads(raw)
    for key in ('schema', 'repository', 'tag', 'tools', 'priority', 'part_size', 'provenance'):
        if cache[key] != lock[key]:
            raise ValueError(f'old CACHE.json {key} differs from reviewed lock')
    entries = {}
    for row in git('ls-tree', '-z', lock['tree_sha']).split(b'\0'):
        if not row:
            continue
        mode_type_oid, name = row.decode().split('\t', 1)
        if not mode_type_oid.startswith('100644 blob '):
            raise ValueError('cache tree contains a nonregular blob')
        entries[name] = mode_type_oid
    return cache, entries


def replacement(cache: dict, entries: dict[str, str], version: str) -> tuple[dict, dict[str, str]]:
    """Drop precisely the previous Clang payload, never another tool's parts."""
    cache, entries = copy.deepcopy(cache), dict(entries)
    old = cache['tools']['clang']['file']
    if cache['tools']['clang']['version'] == version:
        raise ValueError('Clang already has this version; do not mint a redundant tag')
    for name in list(entries):
        if re.fullmatch(re.escape(old) + r'\.part\d+', name):
            del entries[name]
    return cache, entries


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--tag', required=True)
    parser.add_argument('--work', type=Path, required=True)
    args = parser.parse_args()
    if not re.fullmatch(r'harness-cache-[1-9][0-9]*', args.tag):
        raise ValueError('expected a fresh harness-cache-N tag')
    if git('ls-remote', '--tags', 'origin', f'refs/tags/{args.tag}').strip():
        raise ValueError(f'{args.tag} already exists; refusing to replace it')
    args.work.mkdir(parents=True, exist_ok=False)
    lock = json.loads((ROOT / 'engineering/toolchains/agent-cache-lock.json').read_text())
    cache, entries = replacement(*locked_tree(lock), llvm.VERSION)
    cache['tag'] = args.tag
    stage = args.work / f'clang-{llvm.VERSION}'
    # This publisher must verify upstream, not repackage a previous cache.
    llvm.install(stage, use_cache=False)
    archive = args.work / f'clang-{llvm.VERSION}-linux-x64.tar.xz'
    subprocess.run(['tar', '--sort=name', '--mtime=@0', '--owner=0', '--group=0',
                    '--numeric-owner', '-I', 'xz -T2 -6', '-cf', str(archive),
                    '-C', str(args.work), stage.name], check=True)
    digest = llvm.digest(archive)
    spec = {'version': llvm.VERSION, 'file': archive.name, 'sha256': digest,
            'size': archive.stat().st_size, 'root': stage.name, 'kind': 'tar.xz'}
    cache['tools']['clang'] = spec
    cache['provenance']['clang'] = (
        f'official LLVM {llvm.VERSION} asset sha256:{llvm.SHA256}; '
        'Clang/LLD/ASan/UBSan slice, verified by scripts/restore_llvm_oracle_slice.py')
    # Hash-addressed assets never overwrite an existing release payload.
    asset_name = f'clang-{llvm.VERSION}-{digest}.tar.xz'
    asset = args.work / asset_name
    os.link(archive, asset)
    release = json.loads(subprocess.check_output(
        ['gh', 'api', f'repos/{REPO}/releases/tags/{RELEASE}']))
    existing = next((a for a in release['assets'] if a['name'] == asset_name), None)
    if existing:
        if existing.get('digest') != f'sha256:{digest}' or existing['size'] != spec['size']:
            raise ValueError('existing release asset does not match verified archive')
    else:
        subprocess.run(['gh', 'release', 'upload', RELEASE, '--repo', REPO, str(asset)], check=True)
    release_lock = json.loads((ROOT / 'engineering/toolchains/cache-lock.json').read_text())
    provenance = release_lock.setdefault('provenance', {})
    provenance['clang'] = {'commit': git('rev-parse', 'HEAD').decode().strip(),
                           'workflow_run': f'https://github.com/{REPO}/actions/runs/{os.environ["GITHUB_RUN_ID"]}',
                           'upstream_sha256': llvm.SHA256,
                           'note': f'Same verified Clang/LLD/sanitizer archive as {args.tag}.'}
    release_lock['tools']['clang'] = {
        'version': llvm.VERSION, 'sha256': digest,
        'url': f'https://github.com/{REPO}/releases/download/{RELEASE}/{asset_name}',
        'binary': 'bin/clang', 'arguments': ['-dumpversion'], 'identity': llvm.VERSION}

    def blob(name: str, data: bytes) -> None:
        oid = git('hash-object', '-w', '--stdin', data=data).decode().strip()
        entries[name] = f'100644 blob {oid}'

    with archive.open('rb') as stream:
        for index in range((spec['size'] + PART_SIZE - 1) // PART_SIZE):
            blob(f'{archive.name}.part{index:02d}', stream.read(PART_SIZE))
    raw = (json.dumps(cache, indent=2, sort_keys=True) + '\n').encode()
    blob('CACHE.json.part00', raw)
    manifest = ''.join(f"{item['sha256']}  {item['file']}\n"
                       for _, item in sorted(cache['tools'].items()))
    blob('MANIFEST.sha256.part00', (manifest + f'{sha(raw)}  CACHE.json\n').encode())
    blob('README.md.part00', (f'# {args.tag}\n\nVerified current toolchains; '
                             f'Clang {llvm.VERSION} includes LLD and ASan/UBSan.\n').encode())
    parts = {}
    for name in entries:
        match = re.fullmatch(r'(.+)\.part(\d+)', name)
        if match:
            parts[match[1]] = max(parts.get(match[1], 0), int(match[2]) + 1)
    parts['PARTS.tsv'] = 1
    blob('PARTS.tsv.part00', ''.join(f'{n}\t{name}\n' for name, n in sorted(parts.items())).encode())
    tree = git('mktree', data=''.join(f'{mode}\t{name}\n'
                                    for name, mode in sorted(entries.items())).encode()).decode().strip()
    ident = ['-c', 'user.name=lccc-agent-cache', '-c', 'user.email=agent-cache@users.noreply.github.com']
    commit = git(*ident, 'commit-tree', tree, '-m', f'Refresh Clang {llvm.VERSION} in {args.tag}').decode().strip()
    git(*ident, 'tag', '-a', args.tag, commit, '-m', f'Hash-verified toolchains {args.tag}')
    git('push', 'origin', f'refs/tags/{args.tag}')
    cache.update(tag_sha=git('rev-parse', args.tag).decode().strip(), commit_sha=commit,
                 tree_sha=tree, cache_json_sha256=sha(raw))
    artifact = args.work / 'artifact'
    artifact.mkdir()
    for name, result in [('agent-cache-lock.json', cache), ('cache-lock.json', release_lock)]:
        (artifact / name).write_text(json.dumps(result, indent=2, sort_keys=True) + '\n')
        # Small authoritative locks are recoverable even when artifact CDN is blocked.
        payload = json.dumps(result, separators=(',', ':')).replace('%', '%25')
        print(f'::notice title={name}::{payload}', flush=True)
    print(f'Published {args.tag}: clang={llvm.VERSION} archive={digest}', flush=True)


if __name__ == '__main__':
    main()
