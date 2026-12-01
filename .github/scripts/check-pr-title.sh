#!/usr/bin/env bash
# Validate a pull-request title as data. The title is never evaluated as shell
# source. Keep this file byte-for-byte free of repository secrets and of output
# from untrusted commands.
set -euo pipefail
export LC_ALL=C

title="${1-${PR_TITLE-}}"

fail() {
    printf 'invalid pull-request title: %s\n' "$1" >&2
    printf 'expected: <type>(<scope>)!: <subject>\n' >&2
    printf 'types: feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert\n' >&2
    printf 'scope: non-empty; subject: non-empty printable ASCII with an English word\n' >&2
    exit 1
}

# A title is a single line. Reject control characters, carriage returns and
# non-ASCII text before matching the shape.
case "$title" in
    '') fail 'title is empty' ;;
esac
if [[ "$title" == *$'\n'* || "$title" == *$'\r'* ]]; then
    fail 'title must be one line'
fi
if ! [[ "$title" =~ ^[[:print:]]+$ ]]; then
    fail 'title must contain only printable ASCII characters'
fi

# <type>(<scope>)[!]: <subject>
if ! [[ "$title" =~ ^(feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert)\(([^()[:space:]]+)\)(!)?:\ (.+)$ ]]; then
    fail 'title does not match <type>(<scope>)!: <subject>'
fi

type="${BASH_REMATCH[1]}"
scope="${BASH_REMATCH[2]}"
subject="${BASH_REMATCH[4]}"

case "$type" in
    feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert) ;;
    *) fail "unsupported type '$type'" ;;
esac
if [[ -z "$scope" ]]; then
    fail 'scope must not be empty'
fi
if [[ "$subject" != "${subject# }" || "$subject" != "${subject% }" ]]; then
    fail 'subject must not start or end with a space'
fi
# Require at least one run of ASCII letters. This is a shape check, not a claim
# of natural-language detection.
if ! [[ "$subject" =~ [A-Za-z]+ ]]; then
    fail 'subject must contain at least one English word'
fi

printf 'pull-request title accepted: %s\n' "$title"
