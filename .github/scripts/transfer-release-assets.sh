#!/usr/bin/env bash
# Create or resume the workflow-owned draft release, upload the built assets,
# download the exact assets back from GitHub, verify their checksums, and write
# a manifest used by the read-only verification jobs and the final publication
# check. A failed rerun may reuse the same draft: only its expected assets are
# deleted and replaced while it is still a draft.
#
# This is the only pre-publication job that needs draft access, so it is the
# only one granted a contents: write token besides publication.
#
# Usage:
#   transfer-release-assets.sh <tag> <commit> <version> <bundle-version>
#       <true|false> <input-root> <output-root>
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'release asset transfer failed: %s\n' "$1" >&2
    exit 1
}
usage() {
    printf 'usage: %s <tag> <commit> <version> <bundle-version> <true|false> <input-root> <output-root>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 7 ] || usage
tag="$1"
commit="$2"
version="$3"
bundle_version="$4"
prerelease="$5"
input_root="$6"
output_root="$7"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
"$here/check-release-tag.sh" "$tag" validate >/dev/null
[ "$version" = "$("$here/check-release-tag.sh" "$tag" version)" ] || fail 'version does not match tag'
[ "$bundle_version" = "$("$here/check-release-tag.sh" "$tag" bundle-version)" ] || fail 'bundle version does not match tag'
[ "$prerelease" = "$("$here/check-release-tag.sh" "$tag" prerelease)" ] || fail 'prerelease flag does not match tag'
[ -n "${GITHUB_REPOSITORY:-}" ] && [[ "$GITHUB_REPOSITORY" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] \
    || fail 'GITHUB_REPOSITORY is missing or malformed'
[ -n "${GH_TOKEN:-}" ] || fail 'GH_TOKEN is not set'
repo="$GITHUB_REPOSITORY"

dmg_name="TreeRing-${version}-macos-universal.dmg"
tar_name="TreeRing-${version}-linux-x86_64.tar.gz"
macos_input="$input_root/macos"
linux_input="$input_root/linux"
[ -f "$macos_input/$dmg_name" ] || fail 'built DMG is missing'
[ -f "$macos_input/$dmg_name.sha256" ] || fail 'built DMG checksum is missing'
[ -f "$linux_input/$tar_name" ] || fail 'built Linux archive is missing'
[ -f "$linux_input/$tar_name.sha256" ] || fail 'built Linux checksum is missing'
(
    cd "$macos_input"
    sha256sum -c "$dmg_name.sha256"
) >/dev/null || fail 'built DMG checksum is invalid'
(
    cd "$linux_input"
    sha256sum -c "$tar_name.sha256"
) >/dev/null || fail 'built Linux checksum is invalid'

work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/treering-transfer.XXXXXX")"
trap 'rm -rf "$work"' EXIT
mkdir -p "$output_root/macos" "$output_root/linux"

release_json="$work/release.json"
"$here/check-release-draft.sh" "$tag" "$commit" "$prerelease" - "$release_json" create >/dev/null
release_id="$(jq -r '.id' "$release_json")"
[[ "$release_id" =~ ^[1-9][0-9]*$ ]] || fail 'draft release id is not a positive integer'
"$here/check-release-draft.sh" "$tag" "$commit" "$prerelease" "$release_id" "$release_json" >/dev/null

names=("$dmg_name" "$dmg_name.sha256" "$tar_name" "$tar_name.sha256")
expected_names="$(printf '%s\n' "${names[@]}" | sort)"

# A rerun may find a draft left by an earlier failed attempt. Only expected
# asset names may be replaced while the release is still a draft; anything
# unexpected is a hard failure, and a published release never reaches here.
while IFS=$'\t' read -r name asset_id; do
    [ -n "$name" ] || continue
    if ! grep -qxF "$name" <<<"$expected_names"; then
        fail "draft release has an unexpected asset: $name"
    fi
    gh api --method DELETE "repos/$repo/releases/assets/$asset_id" >/dev/null
done < <(jq -r '.assets[] | [.name, (.id | tostring)] | @tsv' "$release_json")

"$here/check-release-draft.sh" "$tag" "$commit" "$prerelease" "$release_id" "$release_json" >/dev/null
if ! jq -e '(.assets | length) == 0' "$release_json" >/dev/null; then
    fail 'draft release still has assets after cleanup'
fi

upload_asset() {
    local source="$1" name="$2" response="$work/upload-$2.json"
    gh api --method POST \
        -H 'Content-Type: application/octet-stream' \
        --input "$source" \
        "https://uploads.github.com/repos/$repo/releases/$release_id/assets?name=$name" > "$response"
    jq -e --arg name "$name" '.name == $name and (.id | type) == "number"' "$response" >/dev/null \
        || fail "upload response is invalid for $name"
}
upload_asset "$macos_input/$dmg_name" "$dmg_name"
upload_asset "$macos_input/$dmg_name.sha256" "$dmg_name.sha256"
upload_asset "$linux_input/$tar_name" "$tar_name"
upload_asset "$linux_input/$tar_name.sha256" "$tar_name.sha256"

# Re-read the same release id after upload. This rejects a draft that was
# deleted and recreated under the same tag while the build was running.
"$here/check-release-draft.sh" "$tag" "$commit" "$prerelease" "$release_id" "$release_json" >/dev/null
actual_names="$(jq -r '.assets[].name' "$release_json" | sort)"
expected_names="$(printf '%s\n' "${names[@]}" | sort)"
[ "$actual_names" = "$expected_names" ] || fail 'draft release asset set is not exactly the expected set'
asset_ids_before="$(jq -S '.assets | map({id,name,size,digest,state}) | sort_by(.id)' "$release_json")"

mkdir -p "$work/download"
while IFS=$'\t' read -r name asset_id; do
    gh api -H 'Accept: application/octet-stream' \
        "repos/$repo/releases/assets/$asset_id" > "$work/download/$name"
done < <(jq -r '.assets[] | [.name, (.id | tostring)] | @tsv' "$release_json")

(
    cd "$work/download"
    sha256sum -c "$dmg_name.sha256"
    sha256sum -c "$tar_name.sha256"
) >/dev/null || fail 'downloaded release asset checksum does not match'

# Re-read once more after downloading. Asset ids, sizes, digests, and state must
# be unchanged for the publication job to trust this manifest.
"$here/check-release-draft.sh" "$tag" "$commit" "$prerelease" "$release_id" "$release_json" >/dev/null
asset_ids_after="$(jq -S '.assets | map({id,name,size,digest,state}) | sort_by(.id)' "$release_json")"
[ "$asset_ids_before" = "$asset_ids_after" ] || fail 'release assets changed during transfer'

cp "$work/download/$dmg_name" "$work/download/$dmg_name.sha256" "$output_root/macos/"
cp "$work/download/$tar_name" "$work/download/$tar_name.sha256" "$output_root/linux/"

assets_ndjson="$work/assets.ndjson"
: > "$assets_ndjson"
for name in "${names[@]}"; do
    file="$work/download/$name"
    asset_id="$(jq -r --arg name "$name" '.assets[] | select(.name == $name) | .id' "$release_json")"
    size="$(wc -c < "$file" | tr -d ' ')"
    api_size="$(jq -r --arg name "$name" '.assets[] | select(.name == $name) | .size' "$release_json")"
    [ "$size" = "$api_size" ] || fail "downloaded size does not match the release API for $name"
    digest="$(jq -r --arg name "$name" '.assets[] | select(.name == $name) | .digest // ""' "$release_json")"
    sha="$(sha256sum "$file" | awk '{print $1}')"
    if [ -n "$digest" ]; then
        [ "$digest" = "sha256:$sha" ] || fail "release API digest does not match the downloaded bytes for $name"
    fi
    digest_json="$(jq -cn --arg value "$digest" 'if $value == "" then null else $value end')"
    jq -cn --arg name "$name" --argjson id "$asset_id" --argjson size "$size" \
        --argjson digest "$digest_json" --arg sha "$sha" \
        '{name: $name, id: $id, size: $size, digest: $digest, sha256: $sha}' >> "$assets_ndjson"
done

jq -s --arg tag "$tag" --arg commit "$commit" --arg version "$version" \
    --arg bundleVersion "$bundle_version" --argjson prerelease "$prerelease" \
    --argjson releaseId "$release_id" \
    '{tag: $tag, commit: $commit, version: $version, bundleVersion: $bundleVersion,
      prerelease: $prerelease, releaseId: $releaseId, assets: .}' \
    "$assets_ndjson" > "$output_root/release-manifest.json"

printf 'transferred and verified release assets: %s\n' "${names[*]}"
