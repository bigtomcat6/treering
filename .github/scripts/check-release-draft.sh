#!/usr/bin/env bash
# Find or create the workflow-owned draft release. Draft releases are private
# and the by-tag endpoint does not reliably return them, so this lists releases
# with a write token, selects the exact tag, and re-reads the numeric release id.
#
# The tag ref is peeled to a commit and compared with the trusted event commit;
# target_commitish is not trusted as the source of that identity.
#
# Usage: check-release-draft.sh <tag> <commit> <true|false> <release-id|-> <json-out> [create]
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'release draft check failed: %s\n' "$1" >&2
    exit 1
}

usage() {
    printf 'usage: %s <tag> <commit> <true|false> <release-id|-> <json-out> [create]\n' "${0##*/}" >&2
    exit 2
}

if [ "$#" -ne 5 ] && [ "$#" -ne 6 ]; then
    usage
fi
tag="$1"
commit="$2"
prerelease="$3"
expected_id="$4"
out="$5"
create="${6:-false}"
if [ "$create" != 'false' ] && [ "$create" != 'create' ]; then
    usage
fi

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
"$here/check-release-tag.sh" "$tag" validate >/dev/null
if ! [[ "$commit" =~ ^[0-9a-f]{40}$ ]]; then
    fail 'commit is not a full lowercase SHA-1 object name'
fi
case "$prerelease" in
    true|false) ;;
    *) fail 'prerelease must be true or false' ;;
esac
if [ "$expected_id" != '-' ] && ! [[ "$expected_id" =~ ^[1-9][0-9]*$ ]]; then
    fail 'expected release id is not a positive integer'
fi
[ -n "${GITHUB_REPOSITORY:-}" ] || fail 'GITHUB_REPOSITORY is not set'
repo="$GITHUB_REPOSITORY"

work="$(mktemp "${TMPDIR:-/tmp}/treering-draft.XXXXXX")"
trap 'rm -f "$work" "$work.pages" "$work.error" "$work.create" "$work.create-error" "$work.create-response"' EXIT

list_release_id() {
    gh api --paginate --slurp "repos/$repo/releases?per_page=100" > "$work.pages" 2> "$work.error" || return 1
    local count
    count="$(jq --arg tag "$tag" '[.[] | .[] | select(.tag_name == $tag)] | length' "$work.pages")" || return 1
    if [ "$count" -gt 1 ]; then
        fail 'more than one release uses the trusted tag'
    fi
    jq -r --arg tag "$tag" '[.[] | .[] | select(.tag_name == $tag)][0].id // empty' "$work.pages"
}

release_id="$(list_release_id)" || fail 'release list could not be read'
if [ -z "$release_id" ] && [ "$create" = 'create' ]; then
    body="$work.create"
    jq -n --arg tag "$tag" --arg commit "$commit" --arg name "TreeRing ${tag#v}" \
        --argjson pre "$prerelease" \
        '{tag_name: $tag, target_commitish: $commit, name: $name,
          draft: true, prerelease: $pre, generate_release_notes: false,
          make_latest: "false"}' > "$body"
    if ! gh api --method POST -H 'Content-Type: application/json' --input "$body" \
        "repos/$repo/releases" > "$work.create-response" 2> "$work.create-error"; then
        release_id="$(list_release_id)" || fail 'release list could not be re-read after create'
    else
        release_id="$(jq -r '.id // empty' "$work.create-response")"
    fi
fi
[ -n "$release_id" ] || fail 'matching draft release was not found or is not visible to this token'
[[ "$release_id" =~ ^[1-9][0-9]*$ ]] || fail 'release id is not a positive integer'

if ! gh api "repos/$repo/releases/$release_id" > "$work" 2> "$work.error"; then
    fail 'release could not be read by its numeric id'
fi

if ! jq -e --arg tag "$tag" --argjson pre "$prerelease" '
    (.id | type) == "number" and
    .id > 0 and
    .tag_name == $tag and
    .draft == true and
    .prerelease == $pre
' "$work" >/dev/null; then
    fail 'release id, tag, draft state, or prerelease flag does not match'
fi
if [ "$expected_id" != '-' ]; then
    if ! jq -e --argjson id "$expected_id" '.id == $id' "$work" >/dev/null; then
        fail 'draft release was replaced by a different release id'
    fi
fi

# The current tag ref must still peel to the trusted commit. Annotated tags are
# resolved through their tag object; nested tag objects are rejected.
if ! ref="$(gh api "repos/$repo/git/ref/tags/$tag")"; then
    fail 'tag ref could not be read'
fi
ref_type="$(jq -r '.object.type // empty' <<<"$ref")"
ref_sha="$(jq -r '.object.sha // empty' <<<"$ref")"
case "$ref_type" in
    commit) tag_commit="$ref_sha" ;;
    tag)
        if ! tag_object="$(gh api "repos/$repo/git/tags/$ref_sha")"; then
            fail 'annotated tag object could not be read'
        fi
        if [ "$(jq -r '.object.type // empty' <<<"$tag_object")" != 'commit' ]; then
            fail 'tag does not dereference directly to a commit'
        fi
        tag_commit="$(jq -r '.object.sha // empty' <<<"$tag_object")"
        ;;
    *) fail 'tag ref does not point to a commit or tag object' ;;
esac
if [ "$tag_commit" != "$commit" ]; then
    fail 'tag no longer points to the trusted event commit'
fi

jq -c . "$work" > "$out"
jq -r .id "$work"
