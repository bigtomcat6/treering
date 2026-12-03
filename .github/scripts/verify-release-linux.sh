#!/usr/bin/env bash
# Verify the Linux archive downloaded back from the GitHub draft release. This
# script is read-only and never launches a GUI or touches the release.
#
# Usage: verify-release-linux.sh <version> <commit> <release-id> <asset-dir> <manifest>
set -euo pipefail
export LC_ALL=C
unset DISPLAY WAYLAND_DISPLAY

fail() {
    printf 'Linux release verification failed: %s\n' "$1" >&2
    exit 1
}
usage() {
    printf 'usage: %s <version> <commit> <release-id> <asset-dir> <manifest>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 5 ] || usage
version="$1"
commit="$2"
release_id="$3"
asset_dir="$4"
manifest="$5"

name="TreeRing-${version}-linux-x86_64.tar.gz"
archive="$asset_dir/$name"
checksum="$asset_dir/$name.sha256"
[ -f "$archive" ] || fail "archive is missing: $name"
[ -f "$checksum" ] || fail 'archive checksum file is missing'
[ -f "$manifest" ] || fail 'release manifest is missing'

jq -e --arg version "$version" --arg commit "$commit" --argjson id "$release_id" '
    .version == $version and .commit == $commit and .releaseId == $id
' "$manifest" >/dev/null || fail 'release manifest identity does not match'
expected_sha="$(jq -r --arg name "$name" '.assets[] | select(.name == $name) | .sha256 // empty' "$manifest")"
[ -n "$expected_sha" ] || fail 'archive is absent from the release manifest'
actual_sha="$(sha256sum "$archive" | awk '{print $1}')"
[ "$actual_sha" = "$expected_sha" ] || fail 'archive SHA-256 does not match the transfer manifest'
(
    cd "$asset_dir"
    sha256sum -c "$name.sha256"
) >/dev/null || fail 'archive SHA-256 does not match the published checksum file'

work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/treering-linux-verify.XXXXXX")"
trap 'rm -rf "$work"' EXIT
tar -xzf "$archive" -C "$work"
top="$work/TreeRing-${version}-linux-x86_64"
[ -d "$top" ] || fail 'archive does not contain the expected top-level directory'

for file in treering treering-askpass LICENSE NOTICE THIRD-PARTY-NOTICES.md; do
    [ -s "$top/$file" ] || fail "archive is missing $file"
done
for binary in treering treering-askpass; do
    [ -x "$top/$binary" ] || fail "$binary is not executable"
    description="$(file -b "$top/$binary")"
    [[ "$description" == *'ELF 64-bit'* && "$description" == *'x86-64'* ]] \
        || fail "$binary is not an x86_64 ELF binary"
    if ldd "$top/$binary" 2>&1 | grep -q 'not found'; then
        fail "$binary has unresolved shared libraries"
    fi
done

run_expect() {
    local expected="$1" check="$2" output="$work/output" rc=0
    shift 2
    set +e
    env -u DISPLAY -u WAYLAND_DISPLAY "$@" >"$output" 2>&1
    rc=$?
    set -e
    if [ "$rc" -ne "$expected" ]; then
        printf '%s\n' "command failed with $rc, expected $expected: $*" >&2
        cat "$output" >&2
        return 1
    fi
    if ! grep -Fq "$check" "$output"; then
        printf 'expected output containing: %s\n' "$check" >&2
        cat "$output" >&2
        return 1
    fi
}

run_expect 2 'usage: treering <repo path>' "$top/treering" \
    || fail 'headless no-argument invocation did not exit 2 with usage'
run_expect 2 'path does not exist: --version' "$top/treering" --version \
    || fail '--version is not treated as an unknown repository path'

# The helper is a small protocol client, not a GUI process. Without its broker
# environment it must fail closed with exit 1 and print nothing to stdout.
set +e
env -u TREERING_ASKPASS_SOCKET -u TREERING_ASKPASS_TOKEN \
    "$top/treering-askpass" 'Password:' >"$work/askpass.out" 2>"$work/askpass.err"
askpass_rc=$?
set -e
[ "$askpass_rc" -eq 1 ] || fail 'askpass helper did not fail closed without broker environment'
if [ -s "$work/askpass.out" ]; then
    fail 'askpass helper printed an answer without a broker'
fi

printf 'Linux release verified: %s\n' "$name"
