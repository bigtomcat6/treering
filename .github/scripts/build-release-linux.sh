#!/usr/bin/env bash
# Build the locked Linux release archive from the hosted x86_64 runner.
#
# Usage: build-release-linux.sh <version> <out-dir>
set -euo pipefail
export LC_ALL=C

usage() {
    printf 'usage: %s <version> <out-dir>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 2 ] || usage
version="$1"
out_dir="$2"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
"$here/check-release-tag.sh" "v$version" validate >/dev/null
mkdir -p "$out_dir"

cd "$repo"
cargo build --release --locked --package treering --package treering-core --bins

work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/treering-linux.XXXXXX")"
trap 'rm -rf "$work"' EXIT
top="TreeRing-${version}-linux-x86_64"
stage="$work/$top"
mkdir -p "$stage"
install -m 755 target/release/treering "$stage/treering"
install -m 755 target/release/treering-askpass "$stage/treering-askpass"
cp LICENSE NOTICE THIRD-PARTY-NOTICES.md "$stage/"

for binary in treering treering-askpass; do
    description="$(file -b "$stage/$binary")"
    if [[ "$description" != *'ELF 64-bit'* || "$description" != *'x86-64'* ]]; then
        printf '%s is not an x86_64 ELF binary: %s\n' "$binary" "$description" >&2
        exit 1
    fi
    if ldd "$stage/$binary" 2>&1 | grep -q 'not found'; then
        printf '%s has unresolved shared libraries\n' "$binary" >&2
        ldd "$stage/$binary" >&2 || true
        exit 1
    fi
done

name="TreeRing-${version}-linux-x86_64.tar.gz"
archive="$out_dir/$name"
rm -f "$archive" "$archive.sha256"
tar -C "$work" -czf "$archive" "$top"
(
    cd "$out_dir"
    sha256sum "$name" > "$name.sha256"
)
printf 'built Linux release archive: %s\n' "$name"
