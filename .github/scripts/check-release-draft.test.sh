#!/usr/bin/env bash
# Regression tests for check-release-draft.sh using a fake `gh` API.
set -euo pipefail
export LC_ALL=C
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
checker="$here/check-release-draft.sh"
work="$(mktemp -d "${TMPDIR:-/tmp}/treering-draft-test.XXXXXX")"
trap 'rm -rf "$work"' EXIT
pass=0
fail=0

tag='v1.2.3-rc.1'
commit='0123456789abcdef0123456789abcdef01234567'
other='fedcba9876543210fedcba9876543210fedcba98'

mkdir -p "$work/bin" "$work/fixtures"
cat > "$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${GH_CALLS:?}"
case "$*" in
    *"/releases?per_page=100"*)
        if [ "${MISSING_RELEASE:-0}" = 1 ]; then
            printf '[[]]\n'
        else
            jq -c '[ [ . ] ]' "$FIXTURE_DIR/release.json"
        fi
        ;;
    *"--method POST"*) cat "$FIXTURE_DIR/release.json" ;;
    *"/git/ref/tags/"*) cat "$FIXTURE_DIR/tag-ref.json" ;;
    *"/git/tags/"*) cat "$FIXTURE_DIR/tag-object.json" ;;
    *"/releases/"*) cat "$FIXTURE_DIR/release.json" ;;
    *) exit 1 ;;
esac
EOF
chmod +x "$work/bin/gh"

write_release() {
    local target="${1:-$commit}" draft="${2:-true}" pre="${3:-true}" id="${4:-101}"
    jq -n \
        --arg tag "$tag" \
        --arg target "$target" \
        --argjson draft "$draft" \
        --argjson pre "$pre" \
        --argjson id "$id" \
        '{id: $id, tag_name: $tag, target_commitish: $target, draft: $draft, prerelease: $pre}' \
        > "$work/fixtures/release.json"
}

write_tag_ref() {
    local type="${1:-commit}" sha="${2:-$commit}"
    jq -n --arg tag "$tag" --arg type "$type" --arg sha "$sha" \
        '{ref: ("refs/tags/" + $tag), object: {type: $type, sha: $sha}}' \
        > "$work/fixtures/tag-ref.json"
}

write_tag_object() {
    local type="${1:-commit}" sha="${2:-$commit}"
    jq -n --arg type "$type" --arg sha "$sha" \
        '{object: {type: $type, sha: $sha}}' > "$work/fixtures/tag-object.json"
}

run_case() {
    local name="$1" expected="$2"
    shift 2
    local out="$work/out.json" rc=0
    rm -f "$out" "$work/calls"
    set +e
    PATH="$work/bin:$PATH" \
        FIXTURE_DIR="$work/fixtures" \
        GH_CALLS="$work/calls" \
        MISSING_RELEASE="${MISSING_RELEASE:-0}" \
        GITHUB_REPOSITORY='bigtomcat6/treering' \
        GH_TOKEN='test-token' \
        "$checker" "$@" > "$work/stdout" 2> "$work/stderr"
    rc=$?
    set -e
    if [ "$expected" = pass ]; then
        if [ "$rc" -ne 0 ] || [ "$(cat "$work/stdout")" != '101' ] || ! jq -e '.id == 101' "$out" >/dev/null 2>&1; then
            printf 'FAIL (expected pass): %s\n' "$name" >&2
            cat "$work/stderr" >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    else
        if [ "$rc" -eq 0 ] || [ -e "$out" ]; then
            printf 'FAIL (expected rejection): %s\n' "$name" >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    fi
}

write_release
write_tag_ref
write_tag_object
run_case 'valid draft' pass "$tag" "$commit" true - "$work/out.json"

# Existing tags make target_commitish uninformative; the peeled tag ref is the
# authority.
write_release 'main'
run_case 'branch target with exact tag ref' pass "$tag" "$commit" true - "$work/out.json"

MISSING_RELEASE=1 run_case 'creates a missing draft' pass "$tag" "$commit" true - "$work/out.json" create
MISSING_RELEASE=1 run_case 'does not create unless requested' fail "$tag" "$commit" true - "$work/out.json"

write_release "$commit" false
run_case 'already published' fail "$tag" "$commit" true - "$work/out.json"

write_release "$commit" true false
run_case 'wrong prerelease flag' fail "$tag" "$commit" true - "$work/out.json"

write_release "$commit" true true 202
run_case 'release replacement' fail "$tag" "$commit" true 101 "$work/out.json"

write_release
write_tag_ref commit "$other"
run_case 'moved tag' fail "$tag" "$commit" true - "$work/out.json"

write_tag_ref tag 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
write_tag_object commit "$commit"
run_case 'annotated tag' pass "$tag" "$commit" true - "$work/out.json"

write_tag_object tag 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
run_case 'nested tag object' fail "$tag" "$commit" true - "$work/out.json"

run_case 'invalid commit' fail "$tag" 'main' true - "$work/out.json"
run_case 'invalid prerelease' fail "$tag" "$commit" yes - "$work/out.json"
run_case 'invalid tag' fail 'v1.2' "$commit" true - "$work/out.json"

printf 'release draft contract: %s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
