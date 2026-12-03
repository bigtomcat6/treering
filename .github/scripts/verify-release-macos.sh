#!/usr/bin/env bash
# Verify the DMG downloaded back from the GitHub draft release. This script is
# run by a read-only job and never touches a release or a signing credential.
#
# Usage: verify-release-macos.sh <version> <bundle-version> <commit> <release-id> <asset-dir> <manifest>
set -euo pipefail
export LC_ALL=C

fail() {
    printf 'macOS release verification failed: %s\n' "$1" >&2
    exit 1
}
usage() {
    printf 'usage: %s <version> <bundle-version> <commit> <release-id> <asset-dir> <manifest>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 6 ] || usage
version="$1"
bundle_version="$2"
commit="$3"
release_id="$4"
asset_dir="$5"
manifest="$6"

dmg_name="TreeRing-${version}-macos-universal.dmg"
dmg="$asset_dir/$dmg_name"
checksum="$asset_dir/$dmg_name.sha256"
[ -f "$dmg" ] || fail "DMG is missing: $dmg_name"
[ -f "$checksum" ] || fail 'DMG checksum file is missing'
[ -f "$manifest" ] || fail 'release manifest is missing'

jq -e --arg version "$version" --arg bundle "$bundle_version" --arg commit "$commit" \
    --argjson id "$release_id" '
        .version == $version and
        .bundleVersion == $bundle and
        .commit == $commit and
        .releaseId == $id
    ' "$manifest" >/dev/null || fail 'release manifest identity does not match'
expected_sha="$(jq -r --arg name "$dmg_name" '.assets[] | select(.name == $name) | .sha256 // empty' "$manifest")"
[ -n "$expected_sha" ] || fail 'DMG is absent from the release manifest'

(
    cd "$asset_dir"
    shasum -a 256 -c "$dmg_name.sha256"
) >/dev/null || fail 'DMG SHA-256 does not match the published checksum file'
actual_sha="$(shasum -a 256 "$dmg" | awk '{print $1}')"
[ "$actual_sha" = "$expected_sha" ] || fail 'DMG SHA-256 does not match the transfer manifest'

# macOS 15 removed the supported way to change the assessment subsystem's global
# state, so never try to mutate it here. Assess the mounted app unconditionally:
# a runner with assessments disabled still reports the notarization source, and
# the source check below must pass either way.
spctl_status="$(spctl --status 2>/dev/null || true)"
[ "$spctl_status" = 'assessments enabled' ] \
    || printf 'warning: Gatekeeper assessments are not globally enabled on this runner; the required assessment still must pass\n' >&2

mount_point="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/treering-dmg.XXXXXX")"
attached=0
cleanup() {
    set +e
    if [ "$attached" -eq 1 ]; then
        hdiutil detach "$mount_point" -quiet >/dev/null 2>&1
    fi
    rm -rf "$mount_point"
}
trap cleanup EXIT INT TERM

hdiutil verify "$dmg" >/dev/null
hdiutil attach -nobrowse -readonly -noautoopen -mountpoint "$mount_point" "$dmg" >/dev/null
attached=1

app="$mount_point/TreeRing.app"
[ -d "$app" ] || fail 'TreeRing.app is missing from the DMG'
[ -x "$app/Contents/MacOS/treering" ] || fail 'app executable is missing'
[ -x "$app/Contents/MacOS/treering-askpass" ] || fail 'askpass helper is missing'
[ -s "$app/Contents/Resources/AppIcon.icns" ] || fail 'app icon is missing'

bundle_id="$(plutil -extract CFBundleIdentifier raw -o - "$app/Contents/Info.plist")"
short_version="$(plutil -extract CFBundleShortVersionString raw -o - "$app/Contents/Info.plist")"
build_version="$(plutil -extract CFBundleVersion raw -o - "$app/Contents/Info.plist")"
[ "$bundle_id" = 'io.github.bigtomcat6.treering' ] || fail 'bundle identifier is wrong'
[ "$short_version" = "$bundle_version" ] && [ "$build_version" = "$bundle_version" ] \
    || fail 'bundle versions are not the canonical numeric versions'
[[ "$short_version" != *-* && "$build_version" != *-* ]] \
    || fail 'bundle versions contain a prerelease suffix'

for binary in treering treering-askpass; do
    arches="$(lipo -archs "$app/Contents/MacOS/$binary")"
    [[ " $arches " == *' arm64 '* && " $arches " == *' x86_64 '* ]] \
        || fail "$binary is not a universal binary"
done

codesign --verify --deep --strict --verbose=2 "$app" >/dev/null
codesign --verify --strict --verbose=2 "$app/Contents/MacOS/treering-askpass" >/dev/null
codesign --verify --verbose=2 "$dmg" >/dev/null

for target in "$app" "$app/Contents/MacOS/treering-askpass"; do
    details="$(codesign -d --verbose=4 "$target" 2>&1)"
    grep -q 'flags=.*runtime' <<<"$details" || fail 'a nested signature lacks the hardened runtime'
    grep -q 'Timestamp=' <<<"$details" || fail 'a nested signature lacks a secure timestamp'
    grep -q 'Authority=Developer ID Application' <<<"$details" || fail 'a nested signature is not Developer ID Application'
    grep -Eq '^TeamIdentifier=[A-Z0-9]+$' <<<"$details" || fail 'a nested signature has no Team ID'
done

# --ignore-cache/--no-cache make the verdict fresh for the temporary mount.
if ! assessment="$(spctl -a -t execute -vv \
    --ignore-cache --no-cache "$app" 2>&1)"; then
    printf '%s\n' "$assessment" >&2
    fail 'Gatekeeper rejected the app'
fi
grep -Fxq 'source=Notarized Developer ID' <<<"$assessment" || fail 'Gatekeeper did not report Notarized Developer ID'
grep -Fq 'origin=Developer ID Application' <<<"$assessment" || fail 'Gatekeeper did not report a Developer ID origin'

xcrun stapler validate "$dmg" >/dev/null
xcrun stapler validate "$app" >/dev/null

for license in LICENSE NOTICE THIRD-PARTY-NOTICES.md; do
    [ -s "$mount_point/$license" ] || fail "installer is missing $license"
done

printf 'macOS release verified: %s\n' "$dmg_name"
