#!/usr/bin/env bash
# Regression tests for the merged release-PR preflight.
set -euo pipefail
export LC_ALL=C
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
checker="$here/check-release-pr.sh"
work="$(mktemp -d "${TMPDIR:-/tmp}/treering-pr-test.XXXXXX")"
trap 'rm -rf "$work"' EXIT
pass=0
fail=0

tag='v0.1.0-rc.1'
commit='0123456789abcdef0123456789abcdef01234567'
other='fedcba9876543210fedcba9876543210fedcba98'
title="chore(release): prepare $tag"

mkdir -p "$work/bin" "$work/fixtures"
cat > "$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$*" in
    *"/commits/"*"/pulls"*) cat "$FIXTURE_FILE" ;;
    *) exit 1 ;;
esac
EOF
chmod +x "$work/bin/gh"

write_pages() {
    printf '%s\n' "$1" > "$work/fixtures/pages.json"
}

run_case() {
    local expected="$1" pages="$2"
    write_pages "$pages"
    local rc=0
    set +e
    PATH="$work/bin:$PATH" \
        FIXTURE_FILE="$work/fixtures/pages.json" \
        GITHUB_REPOSITORY='bigtomcat6/treering' \
        GH_TOKEN='unit-test-token' \
        "$checker" "$tag" "$commit" > "$work/stdout" 2> "$work/stderr"
    rc=$?
    set -e
    if [ "$expected" = pass ]; then
        if [ "$rc" -ne 0 ]; then
            printf 'FAIL (expected pass)\n' >&2
            cat "$work/stderr" >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    else
        if [ "$rc" -eq 0 ]; then
            printf 'FAIL (expected rejection)\n' >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    fi
}

matching() {
    jq -n --arg title "$title" --arg commit "$commit" '[[{
        merged_at: "2026-01-01T00:00:00Z",
        merge_commit_sha: $commit,
        title: $title,
        base: {ref: "main"}
    }]]'
}

run_case pass "$(matching)"
run_case fail "$(jq -n --arg commit "$commit" '[[{
    merged_at: "2026-01-01T00:00:00Z", merge_commit_sha: $commit,
    title: "chore(release): prepare v9.9.9", base: {ref: "main"}
}]]')"
run_case fail "$(jq -n --arg title "$title" --arg commit "$commit" '[[{
    merged_at: "2026-01-01T00:00:00Z", merge_commit_sha: $commit,
    title: $title, base: {ref: "develop"}
}]]')"
run_case fail "$(jq -n --arg title "$title" --arg commit "$other" '[[{
    merged_at: "2026-01-01T00:00:00Z", merge_commit_sha: $commit,
    title: $title, base: {ref: "main"}
}]]')"
run_case fail "$(jq -n --arg title "$title" --arg commit "$commit" '[[{
    merged_at: null, merge_commit_sha: null,
    title: $title, base: {ref: "main"}
}]]')"
run_case fail "$(jq -n --arg title "$title" --arg commit "$commit" '[
    [{merged_at: "x", merge_commit_sha: $commit, title: $title, base: {ref: "main"}}],
    [{merged_at: "x", merge_commit_sha: $commit, title: $title, base: {ref: "main"}}]
]')"
run_case fail '[[]]'

printf 'release PR contract: %s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
