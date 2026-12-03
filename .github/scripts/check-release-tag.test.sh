#!/usr/bin/env bash
# Regression tests for the release-tag contract. Run from any directory.
set -euo pipefail
export LC_ALL=C
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
checker="$here/check-release-tag.sh"
pass=0
fail=0
sentinel="${TMPDIR:-/tmp}/treering-release-tag-sentinel.$$.$RANDOM"
rm -f "$sentinel"
trap 'rm -f "$sentinel"' EXIT

expect_field() {
    local tag="$1" field="$2" expected="$3" actual
    if actual="$("$checker" "$tag" "$field" 2>/dev/null)" && [ "$actual" = "$expected" ]; then
        pass=$((pass + 1))
    else
        printf 'FAIL (expected %s from %s, got %s)\n' "$expected" "$tag" "${actual-<failure>}" >&2
        fail=$((fail + 1))
    fi
}

expect_reject() {
    local tag="$1" field="${2:-validate}" output
    if output="$("$checker" "$tag" "$field" 2>/dev/null)"; then
        printf 'FAIL (expected rejection): %s (output %s)\n' "$tag" "$output" >&2
        fail=$((fail + 1))
    elif [ -n "$output" ]; then
        printf 'FAIL (rejection wrote to stdout): %s\n' "$tag" >&2
        fail=$((fail + 1))
    else
        pass=$((pass + 1))
    fi
}

expect_field 'v0.1.0' version '0.1.0'
expect_field 'v0.1.0' bundle-version '0.1.0'
expect_field 'v0.1.0' prerelease 'false'
expect_field 'v1.2.3' validate 'v1.2.3'
expect_field 'v1.2.3-rc.1' version '1.2.3-rc.1'
expect_field 'v1.2.3-rc.1' bundle-version '1.2.3'
expect_field 'v1.2.3-rc.1' prerelease 'true'
expect_field 'v10.20.30-rc.99' version '10.20.30-rc.99'
expect_field 'v10.20.30-rc.99' bundle-version '10.20.30'

expect_reject ''
expect_reject '1.2.3'
expect_reject 'V1.2.3'
expect_reject 'v1.2'
expect_reject 'v1.2.3.4'
expect_reject 'v01.2.3'
expect_reject 'v1.02.3'
expect_reject 'v1.2.03'
expect_reject 'v1.2.3-'
expect_reject 'v1.2.3-rc'
expect_reject 'v1.2.3-rc.0'
expect_reject 'v1.2.3-rc.01'
expect_reject 'v1.2.3-rc.1.2'
expect_reject 'v1.2.3-rc.1-extra'
expect_reject 'v1.2.3-beta.1'
expect_reject 'v1.2.3+build'
expect_reject 'v1.2.3 '
expect_reject ' v1.2.3'
expect_reject $'v1.2.3\ninjected'
expect_reject $'v1.2.3\rinjected'
expect_reject 'v1.2.3; touch '"$sentinel"
expect_reject 'v1.2.3 $(touch '"$sentinel"')'
expect_reject 'v1234567890.1.1'
expect_reject 'v1.2.3-rc.1234567890'
expect_reject 'v1.2.3' 'unknown-field'

if [ -e "$sentinel" ]; then
    printf 'FAIL: release tag was evaluated as shell source\n' >&2
    fail=$((fail + 1))
else
    pass=$((pass + 1))
fi

printf 'release tag contract: %s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
