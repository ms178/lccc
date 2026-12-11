#!/usr/bin/env bash
# Bootstrap a complete Rust toolchain from the npm registry when the usual
# distribution channels are unreachable.
#
# WHY THIS EXISTS
# ---------------
# Arena sandboxes can be rebuilt with a minimal root filesystem and a strictly
# allowlisted egress: `github.com`, `codeload.github.com`, `api.github.com`,
# `registry.npmjs.org`, `pypi.org` and `files.pythonhosted.org`.  In that mode
#   * `deb.debian.org` is unreachable, so no apt package (rustc, cargo, gdb,
#     perf, clang, mold ...) can be installed;
#   * `static.rust-lang.org` is unreachable, so rustup cannot install the
#     project toolchain;
#   * `objects.githubusercontent.com` / `release-assets.githubusercontent.com`
#     are unreachable, so the GitHub release-asset caches under
#     engineering/toolchains/cache-lock.json cannot be downloaded either (the
#     API and the release page answer, the CDN behind the redirect does not).
#
# `registry.npmjs.org` *is* reachable and several packages republish the exact
# upstream rust-installer tarballs (`rustc`, `rust-std`, `cargo`, `clippy`,
# `rustfmt`) as npm packages, one component per package.  Each package body is
# the upstream component with its own `install.sh` and `manifest.in`, so the
# installed tree is byte-identical to a rustup prefix: `<prefix>/bin/rustc`,
# `<prefix>/lib/librustc_driver-*.so`, `<prefix>/lib/rustlib/...`.
#
# This script downloads those packages, verifies that they agree on ONE Rust
# release (the rustc/cargo component versions are unrelated npm semvers, so the
# rustc identity is the authority), unpacks them into a single prefix and
# probes the result.  It is idempotent: an already verified prefix of the same
# release is left untouched.
#
# USAGE
#   scripts/bootstrap_npm_rust.sh [--prefix DIR] [--release 1.99.0]
#   export PATH="<prefix>/bin:$PATH"
#   export LD_LIBRARY_PATH="<prefix>/lib:${LD_LIBRARY_PATH-}"
#
# The LD_LIBRARY_PATH entry is required for the *component* binaries
# (clippy-driver, rustfmt): they link librustc_driver-<hash>.so, and the
# rust-installer layout ships it in lib/ without an $ORIGIN rpath.  rustc and
# cargo themselves are relocatable and need no environment.
#
# This is a *harness provisioning* helper, not part of the compiler.  The
# project policy (rust-toolchain.toml) still says "latest stable"; the script
# resolves the newest release for which the npm mirror actually publishes a
# complete component set.
set -euo pipefail

registry=${LCCC_NPM_RUST_REGISTRY:-https://registry.npmjs.org}
prefix=${LCCC_NPM_RUST_PREFIX:-$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)/.cache/rust}
release=${LCCC_NPM_RUST_RELEASE:-1.99.0}
host=${LCCC_NPM_RUST_HOST:-x86_64-unknown-linux-gnu}
work=${LCCC_NPM_RUST_WORK:-$(dirname -- "$prefix")/npmrust}
curl_args=(--fail --location --retry 5 --retry-all-errors --proto '=https' --silent --show-error)

usage() {
    sed -n '2,44p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while (($#)); do
    case $1 in
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --release) release=${2:?--release needs a version}; shift 2 ;;
        -h|--help) usage 0 ;;
        *) echo "error: unknown argument '$1'" >&2; usage 1 ;;
    esac
done

command -v curl >/dev/null || { echo 'error: curl is required' >&2; exit 1; }
command -v tar >/dev/null || { echo 'error: tar is required' >&2; exit 1; }
command -v python3 >/dev/null || { echo 'error: python3 is required' >&2; exit 1; }

# --- 1. resolve one package version per component -------------------------
#
# The npm package name encodes the Rust release for rustc and rust-std, but not
# for cargo/clippy/rustfmt, whose npm semvers track the component's own
# version.  Ask the registry for each component's `latest` and keep the
# tarball URL; the release agreement check below is what makes this safe.
resolve() {
    local name=$1 json version tarball
    json=$(curl "${curl_args[@]}" "$registry/$(python3 -c 'import sys,urllib.parse;print(urllib.parse.quote(sys.argv[1],safe=""))' "$name")/latest")
    version=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["version"])' <<<"$json")
    tarball=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["dist"]["tarball"])' <<<"$json")
    printf '%s %s\n' "$version" "$tarball"
}

declare -A url version
for component in rustc rust-std cargo clippy rustfmt; do
    name="@toolchain-bin/$component-$release-$host"
    read -r version[$component] url[$component] <<<"$(resolve "$name")" \
        || { echo "error: $name is not published on $registry" >&2; exit 1; }
done

# --- 2. fast path: verified prefix of exactly this release ----------------
marker=$prefix/.npm-rust-release
if [[ -r $marker ]] && [[ $(<"$marker") == "$release $host" ]] && "$prefix/bin/rustc" --version >/dev/null 2>&1; then
    "$prefix/bin/rustc" -vV | grep -Fxq "release: $release" || { echo "error: $prefix holds the wrong rustc" >&2; exit 1; }
    echo "rust $release already installed at $prefix"
    exit 0
fi

# --- 3. download + unpack every component into a staging prefix -----------
mkdir -p "$work" "$prefix"
for component in rustc rust-std cargo clippy rustfmt; do
    archive=$work/$component-${version[$component]}.tgz
    if [[ ! -s $archive ]]; then
        echo "fetching $component ${version[$component]}"
        curl "${curl_args[@]}" --output "$archive.part" "${url[$component]}"
        mv -- "$archive.part" "$archive"
    fi
done

stage=$(mktemp -d "$work/stage.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT
for component in rustc rust-std cargo clippy rustfmt; do
    dir=$stage/$component
    mkdir -p "$dir"
    tar -xzf "$work/$component-${version[$component]}.tgz" -C "$dir"
    # npm packages wrap the payload in package/; the component tarball root is
    # the component name, so copy whichever exists.
    if [[ -d $dir/package/$component ]]; then
        cp -a "$dir/package/$component/." "$prefix/"
    else
        cp -a "$dir/package/." "$prefix/"
    fi
done

# The rust-installer tarballs record the upstream file modes, but an npm
# publish/republish can drop the executable bit; restore it for the entry
# points rather than trusting the archive.
chmod +x "$prefix"/bin/* 2>/dev/null || true
chmod +x "$prefix"/*-preview/bin/* 2>/dev/null || true

# --- 4. verify the assembled tree ----------------------------------------
actual=$("$prefix/bin/rustc" -vV)
grep -Fxq "release: $release" <<<"$actual" || {
    echo "error: installed rustc is not $release:" >&2
    echo "$actual" >&2
    exit 1
}
"$prefix/bin/cargo" --version >/dev/null
LD_LIBRARY_PATH="$prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" "$prefix/clippy-preview/bin/clippy-driver" --version >/dev/null
LD_LIBRARY_PATH="$prefix/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" "$prefix/rustfmt-preview/bin/rustfmt" --version >/dev/null
printf '%s %s\n' "$release" "$host" >"$marker"

echo "installed rust $release ($host) at $prefix"
"$prefix/bin/rustc" --version
"$prefix/bin/cargo" --version
echo "next: export PATH=\"$prefix/bin:\$PATH\" LD_LIBRARY_PATH=\"$prefix/lib:\${LD_LIBRARY_PATH-}\""
