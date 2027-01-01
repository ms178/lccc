#!/usr/bin/env python3
"""Restore reviewed Rust/Clang release assets, never a remote self-signed hash.

The Clang archive is the same Clang/LLD/sanitizer slice published in the
GitHub-only agent tag. Its reviewed hash and exact version are mandatory;
old assets cannot become acceptable through a label or a remote manifest.
"""
import argparse
import hashlib
import inspect
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
# Older unpatched Python releases lack the security extraction filter. Never
# silently fall back to unrestricted extraction on those hosts.
if not hasattr(tarfile, 'data_filter'):
    try:
        from backports import tarfile
    except ImportError as error:
        raise RuntimeError('Use a patched Python with tarfile.data_filter (or install backports.tarfile)') from error
import tempfile

ROOT = Path(__file__).resolve().parent.parent
LOCK = ROOT / 'engineering/toolchains/cache-lock.json'
AGENT_LOCK = ROOT / 'engineering/toolchains/agent-cache-lock.json'
AGENT_RESTORER = ROOT / 'scripts/restore_agent_toolchain_cache.py'
AGENT_CACHE_TAG = 'harness-cache-10'
VERSIONS = {'rust': '1.100.1', 'clang': '23.1.8'}


def validate(entry, name):
    if entry['version'] != VERSIONS[name]:
        raise ValueError(f'{name}: unexpected cache version')
    if not re.fullmatch(r'[0-9a-f]{64}', entry['sha256']):
        raise ValueError(f'{name}: malformed SHA-256')
    expected = (f'https://github.com/ms178/lccc/releases/download/harness-cache-4/'
                f'{name}-{entry["version"]}-{entry["sha256"]}.tar.xz')
    if entry['url'] != expected:
        raise ValueError(f'{name}: untrusted cache URL')


def verify(root, name):
    command = [str(root / ('bin/rustc' if name == 'rust' else 'bin/clang')),
               '--version' if name == 'rust' else '-dumpversion']
    output = subprocess.check_output(command, text=True).strip()
    actual = output.split()[1] if name == 'rust' else output
    if actual != VERSIONS[name]:
        raise ValueError(f'{name}: installed identity {output!r} is not {VERSIONS[name]}')
    if name == 'rust':
        for binary in ('cargo', 'rustfmt', 'clippy-driver'):
            subprocess.run([str(root / 'bin' / binary), '--version'], check=True)


def extractall_takes_filter():
    """Probe the actual stdlib/backported implementation, not Python's version."""
    try:
        return 'filter' in inspect.signature(tarfile.TarFile.extractall).parameters
    except (TypeError, ValueError):
        return False


def sha256_file(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def unpack(archive, destination):
    if not extractall_takes_filter():
        raise RuntimeError('Secure tar extraction needs a filter-capable Python or backports.tarfile')
    # One packaging directory is removed; data_filter rejects path traversal,
    # absolute symlinks and special devices, including links escaping the root.
    with tarfile.open(archive) as source:
        members = []
        for member in source:
            top, separator, rest = member.name.partition('/')
            if top in ('', '.', '..') or top.startswith('/'):
                raise ValueError('invalid archive root')
            if not separator or not rest:
                continue
            member.name = rest
            if member.islnk():
                if not member.linkname.startswith(top + '/'):
                    raise ValueError('hard link escapes archive root')
                member.linkname = member.linkname[len(top) + 1:]
            members.append(member)
        source.extractall(destination, members=members, filter='data')


def restore_clang_from_agent_cache(entry, prefix):
    """Restore the exact pinned Clang from the immutable, reviewed agent cache.

    The legacy harness-cache-4 asset was rotated away.  The agent cache still
    carries the same Clang archive, independently authenticated by its lock,
    CACHE.json and MANIFEST.sha256.  No version or digest fallback is allowed.
    """
    if not AGENT_LOCK.is_file():
        raise ValueError(f'agent toolchain lock is missing: {AGENT_LOCK}')
    lock = json.loads(AGENT_LOCK.read_text())
    if (lock.get('schema') != 1
            or lock.get('repository') != 'ms178/lccc'
            or lock.get('tag') != AGENT_CACHE_TAG):
        raise ValueError('agent toolchain lock has an unexpected schema, repository or tag')
    spec = lock.get('tools', {}).get('clang')
    if not isinstance(spec, dict):
        raise ValueError('agent toolchain lock does not contain Clang')
    if (spec.get('version') != entry['version']
            or spec.get('sha256') != entry['sha256']):
        raise ValueError(
            'agent cache Clang pin does not exactly match the legacy reviewed version and SHA-256')
    if not AGENT_RESTORER.is_file():
        raise ValueError(f'agent cache restorer is missing: {AGENT_RESTORER}')

    prefix.mkdir(parents=True, exist_ok=True)
    command = [
        sys.executable, str(AGENT_RESTORER),
        '--tag', AGENT_CACHE_TAG,
        '--prefix', str(prefix),
        '--repo', str(ROOT),
        '--remote', 'origin',
        '--lock', str(AGENT_LOCK),
        '--only', 'clang',
        '--no-shims',
    ]
    subprocess.run(command, check=True)
    root = prefix / f'clang-{entry["version"]}'
    verify(root, 'clang')
    # Publish the legacy receipt only after the agent restorer has verified the
    # immutable tag fragments, CACHE.json, the complete manifest and the exact
    # reviewed archive identity, and after the installed binary reports the
    # pinned version.  A failed or partial restore can never receive a marker.
    (root / '.archive-sha256').write_text(entry['sha256'] + '\n')


def restore(entry, name, prefix, downloads):
    validate(entry, name)
    root = prefix / f'{name}-{entry["version"]}'
    marker = root / '.archive-sha256'
    if root.exists():
        if not marker.is_file() or marker.read_text().strip() != entry['sha256']:
            raise ValueError(f'{root}: existing directory is not this verified cache; use a fresh prefix')
        verify(root, name)
        return
    archive = downloads / entry['url'].rsplit('/', 1)[1]
    if not archive.exists():
        part = archive.with_suffix('.partial')
        try:
            subprocess.run(['curl', '--fail', '--location', '--retry', '3', '--proto', '=https',
                            '--output', str(part), entry['url']], check=True)
            part.replace(archive)
        except subprocess.CalledProcessError as error:
            part.unlink(missing_ok=True)
            # curl returns 22 for an HTTP error such as the retired Clang
            # asset's 404.  Only that exact transport failure may use the
            # immutable agent-cache path, and only if its version and SHA
            # exactly match the legacy reviewed lock above.
            if name != 'clang' or error.returncode != 22:
                raise
            restore_clang_from_agent_cache(entry, prefix)
            return
        finally:
            part.unlink(missing_ok=True)
    actual = sha256_file(archive)
    if actual != entry['sha256']:
        raise ValueError(f'{archive}: SHA-256 mismatch; refusing extraction')
    temporary = Path(tempfile.mkdtemp(prefix=f'.{name}-', dir=prefix))
    try:
        unpack(archive, temporary)
        verify(temporary, name)
        (temporary / '.archive-sha256').write_text(actual + '\n')
        # mkdtemp is private while verifying. Installed tool prefixes must be
        # traversable when root publishes shims for other users. The caller's
        # parent-prefix permissions still control access to private installs.
        temporary.chmod(0o755)
        temporary.rename(root)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--prefix', type=Path, required=True)
    parser.add_argument('--tool', choices=['all', *VERSIONS], default='all')
    parser.add_argument('--lock', type=Path, default=LOCK)
    args = parser.parse_args()
    lock = json.loads(args.lock.read_text())
    if lock.get('schema') != 1 or lock.get('repository') != 'ms178/lccc' or lock.get('tag') != 'harness-cache-4':
        raise ValueError('unknown cache lock schema or transport')
    args.prefix.mkdir(parents=True, exist_ok=True)
    downloads = args.prefix / 'dl'
    downloads.mkdir(exist_ok=True)
    for name in VERSIONS if args.tool == 'all' else [args.tool]:
        restore(lock['tools'][name], name, args.prefix, downloads)


if __name__ == '__main__':
    main()
