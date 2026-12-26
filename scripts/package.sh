#!/usr/bin/env bash
# Packages a release binary and smoke-tests the archive on this host. musl binaries must be static.
# Usage: scripts/package.sh <tag> <binary> <target> <outdir>
set -euo pipefail
tag=$1 binary=$2 target=$3 outdir=$4
root=$(cd "$(dirname "$0")/.." && pwd)

version=$("$binary" --version)
if [[ $tag != "v${version#offload }" ]]; then
    echo "tag $tag does not match the binary's version ($version)" >&2
    exit 1
fi

if [[ $target == *-linux-musl ]]; then
    # A dynamic executable names an interpreter or needs a shared library.
    headers=$(readelf -ld "$binary")
    if grep -qE 'INTERP|\(NEEDED\)' <<<"$headers"; then
        echo "$binary is not statically linked" >&2
        exit 1
    fi
fi

name=offload-$tag-$target
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/$name" "$work/smoke" "$outdir"
cp "$binary" "$work/$name/offload"
cp "$root/LICENSE" "$work/$name/LICENSE"
# Keeps macOS tar from adding AppleDouble entries.
COPYFILE_DISABLE=1 tar -C "$work" -czf "$outdir/$name.tar.gz" "$name"

tar -C "$work/smoke" -xzf "$outdir/$name.tar.gz"
[[ $("$work/smoke/$name/offload" --version) == "$version" ]]
"$work/smoke/$name/offload" --help >/dev/null
