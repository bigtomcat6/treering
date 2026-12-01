#!/usr/bin/env bash
# Regression tests for check-pr-title.sh. Run from any directory.
set -euo pipefail
export LC_ALL=C
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
checker="$here/check-pr-title.sh"
pass=0
fail=0
sentinel="${TMPDIR:-/tmp}/treering-title-sentinel.$$.$RANDOM"
rm -f "$sentinel"
trap 'rm -f "$sentinel"' EXIT

expect_pass() {
    local title="$1"
    if "$checker" "$title" >/dev/null 2>&1; then
        pass=$((pass + 1))
    else
        printf 'FAIL (expected pass): %s\n' "$title" >&2
        "$checker" "$title" >&2 || true
        fail=$((fail + 1))
    fi
}

expect_fail() {
    local title="$1"
    if "$checker" "$title" >/dev/null 2>&1; then
        printf 'FAIL (expected rejection): %s\n' "$title" >&2
        fail=$((fail + 1))
    else
        pass=$((pass + 1))
    fi
}

expect_pass 'feat(core): add repository discovery'
expect_pass 'fix(gpui)!: reject stale selection'
expect_pass 'docs(readme): explain local build'
expect_pass 'ci(actions): pin the hosted runner'
expect_pass 'chore(deps): update the lockfile'
expect_pass 'revert(core): undo graph change'
expect_pass 'perf(graph): reduce row allocations'
expect_pass 'test(find): cover an empty query'
expect_pass 'build(cargo): keep dependency pins'
expect_pass 'refactor(actions): split the engine'
expect_pass 'style(core): normalize spacing'
expect_pass 'feat(core): support 2.47 and newer'
expect_pass 'fix(core): handle $(touch '"$sentinel"') literally'

# The dollar/parenthesis case above must remain literal data, never a command.
if [ -e "$sentinel" ]; then
    printf 'FAIL: title interpolation executed a command\n' >&2
    fail=$((fail + 1))
else
    pass=$((pass + 1))
fi

expect_fail ''
expect_fail 'feat: add thing'
expect_fail 'Feat(core): add thing'
expect_fail 'feat(): add thing'
expect_fail 'feat(core) add thing'
expect_fail 'feat(core):'
expect_fail 'feat(core):  double space'
expect_fail 'feat(core): added '
expect_fail 'feat(core): 123'
expect_fail 'feat(core): 修复'
expect_fail 'feat(core): add	thing'
expect_fail $'feat(core): add thing\ninjected'
expect_fail 'unknown(core): add thing'
expect_fail 'feat(core)! add thing'
expect_fail 'feat(core/sc ope): add thing'
expect_pass 'feat(core): add  thing'

printf 'title checker: %s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
