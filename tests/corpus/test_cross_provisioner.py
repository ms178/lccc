"""Behavioural contracts for the rootless cross-toolchain provisioner.

The execution proof belongs to the cross suites.  These tests keep the two
host-discovery repairs from silently reverting:

* `archive_name` must read the *filename* out of `apt-get --print-uris`, whose
  real format ends in `SHA256:<digest>` -- treating the last field as the name
  disabled every cache hit;
* `find_ldconfig` must find the standard absolute binary that a minimal
  agent/root `PATH` omits.

Both functions are extracted from the script and executed against stubs, so a
behavioural regression fails here instead of only in a host-dependent lane.  A
source-text assertion would pass on a rewrite that no longer works.
"""
from pathlib import Path
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "ensure_cross_toolchains.sh"


def extract_function(name: str) -> str:
    """Return the shell source of ``name`` from the provisioner."""
    text = SCRIPT.read_text(encoding="utf-8")
    start = text.index(f"{name}() {{")
    end = text.index("\n}\n", start) + 3
    return text[start:end]


class CrossProvisionerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = SCRIPT.read_text(encoding="utf-8")

    def test_shell_syntax(self):
        subprocess.run(["bash", "-n", str(SCRIPT)], check=True)

    def test_archive_name_uses_apt_filename_not_digest(self):
        # Execute the production function, not a Python reimplementation.  The
        # real apt format ends in SHA256:<digest>; treating $NF as the archive
        # name silently disabled both cache hits and download accounting.
        probe = extract_function("archive_name") + r'''
apt-get() {
    printf "'https://invalid.example/example_1.0_amd64.deb' example_1.0_amd64.deb 123 SHA256:deadbeef\n"
}
apt_opts=()
result=$(archive_name example-package)
[ "$result" = example_1.0_amd64.deb ] || { echo "got: $result" >&2; exit 1; }
'''
        result = subprocess.run(["bash", "-c", probe], text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_cross_generation_uses_system_gcc_not_path_oracle(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            system = root / "system-gcc"
            system.write_text("#!/bin/sh\necho 13.3.0\n")
            system.chmod(0o755)
            oracle = root / "gcc"
            oracle.write_text("#!/bin/sh\necho 16.2.0\n")
            oracle.chmod(0o755)
            probe = extract_function("system_gcc_major") + f'''
LCCC_CROSS_SYSTEM_GCC="{system}"
PATH="{root}:$PATH"
result=$(system_gcc_major)
[ "$result" = 13 ] || {{ echo "got: [$result]" >&2; exit 1; }}
'''
            result = subprocess.run(["bash", "-c", probe], text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_find_ldconfig_finds_absolute_binary_outside_path(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            sbin = Path(tmp) / "sbin"
            sbin.mkdir()
            fake = sbin / "ldconfig"
            fake.write_text("#!/bin/sh\nexit 0\n")
            fake.chmod(0o755)
            probe = extract_function("find_ldconfig") + f'''
CROSS_SBIN_DIRS=("{sbin}" "/nonexistent-sbin")
PATH=/nonexistent-bin
found=$(find_ldconfig)
[ "$found" = "{fake}" ] || {{ echo "got: [$found]" >&2; exit 1; }}
'''
            result = subprocess.run(["bash", "-c", probe], text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_find_ldconfig_is_empty_when_absent(self):
        probe = extract_function("find_ldconfig") + r'''
CROSS_SBIN_DIRS=("/nonexistent-a" "/nonexistent-b")
PATH=/nonexistent-bin
found=$(find_ldconfig)
[ -z "$found" ] || { echo "got: [$found]" >&2; exit 1; }
'''
        result = subprocess.run(["bash", "-c", probe], text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_find_ldconfig_prefers_path_lookup(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            bindir = Path(tmp) / "bin"
            bindir.mkdir()
            fake = bindir / "ldconfig"
            fake.write_text("#!/bin/sh\nexit 0\n")
            fake.chmod(0o755)
            probe = extract_function("find_ldconfig") + f'''
CROSS_SBIN_DIRS=("/nonexistent-a")
PATH="{bindir}"
found=$(find_ldconfig)
[ "$found" = "{fake}" ] || {{ echo "got: [$found]" >&2; exit 1; }}
'''
            result = subprocess.run(["bash", "-c", probe], text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_missing_ldconfig_fails_the_step_rather_than_skipping_it(self):
        # A host with no ldconfig at all must be an error: the old code skipped
        # the step and let a later `as --version` probe report something else.
        start = self.text.index("ldconfig_bin=$(find_ldconfig)")
        block = self.text[start:self.text.index("\n# Versioned compiler packages", start)]
        self.assertIn("loader_cache_failed=1", block.split("else", 1)[1])
        self.assertNotIn("sudo -n ldconfig", self.text)

    def _run_fetch_probe(self, tmp_path: Path, apt_script: str, extra_setup: str) -> subprocess.CompletedProcess:
        bindir = tmp_path / "bin"
        bindir.mkdir()
        apt_bin = bindir / "apt-get"
        apt_bin.write_text("#!/usr/bin/env bash\nset -uo pipefail\n" + apt_script, encoding="utf-8")
        apt_bin.chmod(0o755)
        work = tmp_path / "work"
        cache = tmp_path / "cache"
        work.mkdir()
        cache.mkdir()
        funcs = "\n".join(
            extract_function(name)
            for name in (
                "have",
                "archive_name",
                "cross_as_root",
                "cross_apt_update",
                "cross_archive_ready",
                "fetch_cross_archives",
            )
        )
        script = (
            "set -uo pipefail\n"
            + funcs
            + f'''
work="{work}"
deb_cache="{cache}"
apt_opts=()
pkgs=(qemu-user binutils-aarch64-linux-gnu)
missing=()
cached=0
fetched=0
to_fetch=()
declare -A pkg_archive=()
declare -A pkg_was_cached=()
export LCCC_CROSS_APT_NO_SUDO=1
export LCCC_CROSS_APT_RETRY_DELAY=0
export PATH="{bindir}:$PATH"
cd "$work"
{extra_setup}
fetch_cross_archives
echo "SUMMARY cached=$cached fetched=$fetched missing=${{missing[*]}}"
'''
        )
        return subprocess.run(["bash", "-c", script], text=True, capture_output=True)

    def test_stale_index_refreshes_and_reresolves_updated_archive(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "updated"
            log = root / "calls.log"
            apt_script = f'''
print_uris=0
cmd=""
pkgs=()
for a in "$@"; do
    case "$a" in
        --print-uris) print_uris=1 ;;
        update|download) cmd="$a" ;;
        -*) ;;
        *) pkgs+=("$a") ;;
    esac
done
echo "$cmd $print_uris ${{pkgs[*]}}" >> "{log}"
if [[ "$cmd" == update ]]; then
    : > "{state}"
    exit 0
fi
if [[ "$cmd" == download && "$print_uris" == 1 ]]; then
    for p in "${{pkgs[@]}}"; do
        if [[ "$p" == binutils-aarch64-linux-gnu ]]; then
            if [[ -f "{state}" ]]; then
                echo "'https://example/pool/binutils-aarch64-linux-gnu_2.42-new_amd64.deb' binutils-aarch64-linux-gnu_2.42-new_amd64.deb 123 SHA256:new"
            else
                echo "'https://example/pool/binutils-aarch64-linux-gnu_2.42-old_amd64.deb' binutils-aarch64-linux-gnu_2.42-old_amd64.deb 123 SHA256:old"
            fi
        else
            echo "'https://example/pool/${{p}}_1.0_amd64.deb' ${{p}}_1.0_amd64.deb 123 SHA256:ok"
        fi
    done
    exit 0
fi
if [[ "$cmd" == download ]]; then
    rc=0
    for p in "${{pkgs[@]}}"; do
        if [[ "$p" == binutils-aarch64-linux-gnu && ! -f "{state}" ]]; then
            echo "E: Failed to fetch https://example/pool/binutils-aarch64-linux-gnu_2.42-old_amd64.deb  404  Not Found" >&2
            rc=100
        elif [[ "$p" == binutils-aarch64-linux-gnu ]]; then
            echo deb > "binutils-aarch64-linux-gnu_2.42-new_amd64.deb"
        else
            echo deb > "${{p}}_1.0_amd64.deb"
        fi
    done
    exit "$rc"
fi
exit 1
'''
            res = self._run_fetch_probe(root, apt_script, "")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn("SUMMARY cached=0 fetched=2 missing=", res.stdout)
            self.assertTrue((root / "work" / "binutils-aarch64-linux-gnu_2.42-new_amd64.deb").is_file())
            self.assertTrue((root / "cache" / "binutils-aarch64-linux-gnu_2.42-new_amd64.deb").is_file())
            calls = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(sum(1 for c in calls if c.startswith("update ")), 1, calls)

    def test_warm_cache_skips_update_and_download(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            log = root / "calls.log"
            apt_script = f'''
print_uris=0
cmd=""
pkgs=()
for a in "$@"; do
    case "$a" in
        --print-uris) print_uris=1 ;;
        update|download) cmd="$a" ;;
        -*) ;;
        *) pkgs+=("$a") ;;
    esac
done
echo "$cmd $print_uris ${{pkgs[*]}}" >> "{log}"
if [[ "$cmd" == download && "$print_uris" == 1 ]]; then
    for p in "${{pkgs[@]}}"; do
        echo "'https://example/pool/${{p}}_1.0_amd64.deb' ${{p}}_1.0_amd64.deb 123 SHA256:ok"
    done
    exit 0
fi
exit 1
'''
            setup = '''
echo deb > "$deb_cache/qemu-user_1.0_amd64.deb"
echo deb > "$deb_cache/binutils-aarch64-linux-gnu_1.0_amd64.deb"
'''
            res = self._run_fetch_probe(root, apt_script, setup)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn("SUMMARY cached=2 fetched=0 missing=", res.stdout)
            calls = log.read_text(encoding="utf-8").splitlines()
            self.assertFalse(any(c.startswith("update ") or c.startswith("download 0 ") for c in calls), calls)

    def test_persistent_download_failure_logs_error_and_records_missing(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            apt_script = '''
print_uris=0
cmd=""
pkgs=()
for a in "$@"; do
    case "$a" in
        --print-uris) print_uris=1 ;;
        update|download) cmd="$a" ;;
        -*) ;;
        *) pkgs+=("$a") ;;
    esac
done
if [[ "$cmd" == update ]]; then
    exit 0
fi
if [[ "$cmd" == download && "$print_uris" == 1 ]]; then
    for p in "${pkgs[@]}"; do
        echo "'https://example/pool/${p}_1.0_amd64.deb' ${p}_1.0_amd64.deb 123 SHA256:ok"
    done
    exit 0
fi
if [[ "$cmd" == download ]]; then
    rc=0
    for p in "${pkgs[@]}"; do
        if [[ "$p" == binutils-aarch64-linux-gnu ]]; then
            echo "E: Failed to fetch https://example/pool/binutils-aarch64-linux-gnu_1.0_amd64.deb  503  Service Unavailable" >&2
            rc=100
        else
            echo deb > "${p}_1.0_amd64.deb"
        fi
    done
    exit "$rc"
fi
exit 1
'''
            res = self._run_fetch_probe(root, apt_script, "")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn("SUMMARY cached=0 fetched=1 missing=binutils-aarch64-linux-gnu", res.stdout)
            self.assertIn("503  Service Unavailable", res.stderr)


if __name__ == "__main__":
    unittest.main()
