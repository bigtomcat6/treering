#!/usr/bin/env bash
# Prove that the tagged commit is the exact squash-merge commit of a merged
# release pull request targeting main, with the runbook's release title.
# Read-only: needs contents: read and pull-requests: read.
#
# Usage: check-release-pr.sh <tag> <commit>
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'release pull-request check failed: %s\n' "$1" >&2
    exit 1
}
usage() {
    printf 'usage: %s <tag> <commit>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 2 ] || usage
tag="$1"
commit="$2"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
"$here/check-release-tag.sh" "$tag" validate >/dev/null
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || fail 'commit is not a full lowercase SHA-1 object name'
[ -n "${GITHUB_REPOSITORY:-}" ] || fail 'GITHUB_REPOSITORY is not set'
[ -n "${GH_TOKEN:-}" ] || fail 'GH_TOKEN is not set'
repo="$GITHUB_REPOSITORY"

work="$(mktemp "${TMPDIR:-/tmp}/treering-pr.XXXXXX")"
trap 'rm -f "$work" "$work.error"' EXIT
if ! gh api --paginate --slurp "repos/$repo/commits/$commit/pulls?per_page=100" \
    > "$work" 2> "$work.error"; then
    fail 'pull requests for the tagged commit could not be read'
fi

expected_title="chore(release): prepare $tag"
if ! jq -e --arg commit "$commit" --arg title "$expected_title" '
    [.[] | .[] | select(
        .merged_at != null and
        .merge_commit_sha == $commit and
        .base.ref == "main" and
        .title == $title
    )] | length == 1
' "$work" >/dev/null; then
    fail 'tagged commit is not the exact merged main release pull request'
fi

printf 'release pull request verified for %s at %s\n' "$tag" "$commit"
