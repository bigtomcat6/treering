#!/usr/bin/env bash
# Validate a release tag as data and print one derived field.
#
# Tags are the only release trigger. Accept standard stable semantic versions
# and the repository's release-candidate form:
#
#   v<major>.<minor>.<patch>
#   v<major>.<minor>.<patch>-rc.<positive-number>
#
# Components are non-negative decimal integers without leading zeroes. Each is
# limited to nine digits so the bundle version stays a canonical numeric Apple
# version and asset names remain bounded. The tag is never evaluated as shell
# source.
set -euo pipefail
export LC_ALL=C

usage() {
    printf 'usage: %s <tag> validate|version|bundle-version|prerelease\n' "${0##*/}" >&2
    exit 2
}

fail() {
    printf 'invalid release tag\n' >&2
    printf 'expected v<major>.<minor>.<patch> or v<major>.<minor>.<patch>-rc.<n>\n' >&2
    exit 1
}

[ "$#" -eq 2 ] || usage
tag="$1"
field="$2"

case "$field" in
    validate|version|bundle-version|prerelease) ;;
    *) usage ;;
esac

# Bound the input before matching and reject anything that is not one line of
# ASCII. The regex below is the complete shape contract.
if [ -z "$tag" ] || [ "${#tag}" -gt 128 ]; then
    fail
fi
if [[ "$tag" == *$'\n'* || "$tag" == *$'\r'* ]] || ! [[ "$tag" =~ ^[[:print:]]+$ ]]; then
    fail
fi

version_re='^v(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})(-rc\.([1-9][0-9]{0,8}))?$'
if ! [[ "$tag" =~ $version_re ]]; then
    fail
fi

stable_version="${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.${BASH_REMATCH[3]}"
if [ -n "${BASH_REMATCH[4]}" ]; then
    prerelease='true'
    version="${stable_version}-rc.${BASH_REMATCH[5]}"
else
    prerelease='false'
    version="$stable_version"
fi

case "$field" in
    validate) printf '%s\n' "$tag" ;;
    version) printf '%s\n' "$version" ;;
    bundle-version) printf '%s\n' "$stable_version" ;;
    prerelease) printf '%s\n' "$prerelease" ;;
esac
