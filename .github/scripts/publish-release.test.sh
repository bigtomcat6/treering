#!/usr/bin/env bash
# Regression tests for publish-release.sh, especially the final
# prerelease/make_latest decision and replacement checks. Uses a fake `gh`.
set -euo pipefail
export LC_ALL=C
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
publisher="$here/publish-release.sh"
work="$(mktemp -d "${TMPDIR:-/tmp}/treering-publish-test.XXXXXX")"
trap 'rm -rf "$work"' EXIT
pass=0
fail=0

mkdir -p "$work/bin" "$work/fixtures"
cat > "$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${GH_CALLS:?}"
case "$*" in
    *"/releases?per_page=100"*) jq -c '[ [ . ] ]' "$FIXTURE_DIR/release.json" ;;
    *"--method PATCH"*)
        input=''
        previous=''
        for argument in "$@"; do
            if [ "$previous" = '--input' ]; then input="$argument"; fi
            previous="$argument"
        done
        [ -n "$input" ] || exit 1
        cp "$input" "${PATCH_BODY:?}"
        cat "$FIXTURE_DIR/release-published.json"
        ;;
    *"/git/ref/tags/"*) cat "$FIXTURE_DIR/tag-ref.json" ;;
    *"/releases/"*) cat "$FIXTURE_DIR/release.json" ;;
    *) exit 1 ;;
esac
EOF
chmod +x "$work/bin/gh"

write_manifest() {
    local version="$1" prerelease="$2" release_id="$3" digest="${4:-null}"
    jq -n --arg version "$version" --argjson pre "$prerelease" --argjson id "$release_id" \
        --argjson digest "$digest" '
        {tag: ("v" + $version), commit: "0123456789abcdef0123456789abcdef01234567",
         version: $version, bundleVersion: ($version | sub("-rc\\.[0-9]+$"; "")),
         prerelease: $pre, releaseId: $id,
         assets: [range(1;5) | {name: ("asset-" + tostring), id: ., size: 10,
                  digest: $digest, sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}
    ' > "$work/fixtures/manifest.json"
}

write_release() {
    local version="$1" prerelease="$2" release_id="$3" digest="${4:-null}" draft="${5:-true}"
    jq -n --arg tag "v$version" --argjson pre "$prerelease" --argjson id "$release_id" \
        --argjson digest "$digest" --argjson draft "$draft" '
        {id: $id, tag_name: $tag, target_commitish: "0123456789abcdef0123456789abcdef01234567",
         draft: $draft, prerelease: $pre,
         assets: [range(1;5) | {name: ("asset-" + tostring), id: ., size: 10,
                  digest: $digest, state: "uploaded"}]}
    ' > "$work/fixtures/release.json"
    jq -n --arg tag "v$version" '{
        ref: ("refs/tags/" + $tag),
        object: {type: "commit", sha: "0123456789abcdef0123456789abcdef01234567"}
    }' > "$work/fixtures/tag-ref.json"
    jq -n --arg tag "v$version" --argjson pre "$prerelease" --argjson id "$release_id" '
        {id: $id, tag_name: $tag, draft: false, prerelease: $pre, html_url: "https://example.invalid/release"}
    ' > "$work/fixtures/release-published.json"
}

run_publish() {
    local expected="$1" version="$2" prerelease="$3" release_id="$4" manifest="$5"
    shift 5
    rm -f "$work/calls" "$work/patch-body"
    local rc=0
    set +e
    PATH="$work/bin:$PATH" \
        FIXTURE_DIR="$work/fixtures" \
        GH_CALLS="$work/calls" \
        PATCH_BODY="$work/patch-body" \
        GITHUB_REPOSITORY='bigtomcat6/treering' \
        GH_TOKEN='unit-test-token' \
        "$publisher" "v$version" '0123456789abcdef0123456789abcdef01234567' \
        "$version" "$prerelease" "$release_id" "$manifest" > "$work/stdout" 2> "$work/stderr"
    rc=$?
    set -e
    if [ "$expected" = pass ]; then
        if [ "$rc" -ne 0 ] || [ ! -s "$work/patch-body" ]; then
            printf 'FAIL (expected publish): %s\n' "$version" >&2
            cat "$work/stderr" >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    else
        if [ "$rc" -eq 0 ] || [ -e "$work/patch-body" ]; then
            printf 'FAIL (expected rejection): %s\n' "$version" >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    fi
}

write_manifest '1.2.3-rc.1' true 101
write_release '1.2.3-rc.1' true 101
run_publish pass '1.2.3-rc.1' true 101 "$work/fixtures/manifest.json"
jq -e '.draft == false and .prerelease == true and .make_latest == "false"' "$work/patch-body" >/dev/null \
    || { printf 'FAIL: release candidate was not published as an explicit non-latest prerelease\n' >&2; fail=$((fail + 1)); }

write_manifest '1.2.3' false 102
write_release '1.2.3' false 102
run_publish pass '1.2.3' false 102 "$work/fixtures/manifest.json"
jq -e '.draft == false and .prerelease == false and .make_latest == "true"' "$work/patch-body" >/dev/null \
    || { printf 'FAIL: stable release was not published as latest\n' >&2; fail=$((fail + 1)); }

write_manifest '1.2.3-rc.1' true 101
write_release '1.2.3-rc.1' true 101 'null' false
run_publish fail '1.2.3-rc.1' true 101 "$work/fixtures/manifest.json"

write_manifest '1.2.3-rc.1' true 101 '"sha256:deadbeef"'
write_release '1.2.3-rc.1' true 101 'null'
run_publish fail '1.2.3-rc.1' true 101 "$work/fixtures/manifest.json"

printf 'release publication contract: %s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
