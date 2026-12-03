#!/usr/bin/env bash
# Final publication check. Runs only after both read-only verifiers succeeded.
# It re-reads the draft, compares asset ids/sizes/digests with the transfer
# manifest, refuses an already published release, and only then publishes.
#
# Usage: publish-release.sh <tag> <commit> <version> <true|false> <release-id> <manifest>
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'release publication failed: %s\n' "$1" >&2
    exit 1
}
usage() {
    printf 'usage: %s <tag> <commit> <version> <true|false> <release-id> <manifest>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 6 ] || usage
tag="$1"
commit="$2"
version="$3"
prerelease="$4"
release_id="$5"
manifest="$6"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
"$here/check-release-tag.sh" "$tag" validate >/dev/null
[ "$version" = "$("$here/check-release-tag.sh" "$tag" version)" ] || fail 'version does not match tag'
[ "$prerelease" = "$("$here/check-release-tag.sh" "$tag" prerelease)" ] || fail 'prerelease flag does not match tag'
[[ "$release_id" =~ ^[1-9][0-9]*$ ]] || fail 'release id is not a positive integer'
[ -f "$manifest" ] || fail 'transfer manifest is missing'
[ -n "${GITHUB_REPOSITORY:-}" ] || fail 'GITHUB_REPOSITORY is not set'
repo="$GITHUB_REPOSITORY"
work="$(mktemp -d "${TMPDIR:-/tmp}/treering-publish.XXXXXX")"
trap 'rm -rf "$work"' EXIT

jq -e --arg tag "$tag" --arg commit "$commit" --arg version "$version" \
    --argjson id "$release_id" --argjson pre "$prerelease" '
        .tag == $tag and .commit == $commit and .version == $version and
        .releaseId == $id and .prerelease == $pre and
        (.assets | type) == "array" and (.assets | length) == 4
    ' "$manifest" >/dev/null || fail 'transfer manifest does not match this release'

release_json="$work/release.json"
"$here/check-release-draft.sh" "$tag" "$commit" "$prerelease" "$release_id" "$release_json" >/dev/null

expected_assets="$(jq -S '.assets | map({name, id, size, digest}) | sort_by(.id)' "$manifest")"
actual_assets="$(jq -S '.assets | map({name, id, size, digest}) | sort_by(.id)' "$release_json")"
[ "$expected_assets" = "$actual_assets" ] || fail 'draft release assets differ from the verified transfer manifest'
if ! jq -e 'all(.assets[]; .state == "uploaded")' "$release_json" >/dev/null; then
    fail 'one or more draft release assets are not in the uploaded state'
fi

body="$work/publish.json"
# The first and all release candidates are explicitly prereleases and must never
# become the repository's latest release. Stable tags become latest only at the
# final publication step.
if [ "$prerelease" = 'true' ]; then
    make_latest='false'
else
    make_latest='true'
fi
jq -n --argjson pre "$prerelease" --arg latest "$make_latest" \
    '{draft: false, prerelease: $pre, make_latest: $latest}' > "$body"
response="$work/response.json"
if ! gh api --method PATCH -H 'Content-Type: application/json' --input "$body" "repos/$repo/releases/$release_id" > "$response"; then
    fail 'release publication request failed'
fi
jq -e --argjson id "$release_id" --argjson pre "$prerelease" '
    .id == $id and .draft == false and .prerelease == $pre
' "$response" >/dev/null || fail 'publication response does not show the expected published release'

printf 'published release %s (%s)\n' "$tag" "$(jq -r '.html_url // empty' "$response")"
