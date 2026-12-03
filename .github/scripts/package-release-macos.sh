#!/usr/bin/env bash
# Sign and notarize the universal app, staple its ticket, then build, sign,
# notarize, and staple the final DMG. All Apple credentials are read only from
# the explicitly passed environment of the one signing step. No secret is
# printed. The temporary keychain and key material are removed on every exit.
#
# Usage: package-release-macos.sh <version> <bundle-version> <app-dir> <out-dir>
set -euo pipefail
# Keep credential payloads available to this shell but out of child environments.
export -n APPLE_CERTIFICATE_PASSWORD APPLE_CERTIFICATE_P12_BASE64 APPLE_NOTARY_KEY_P8_BASE64
export LC_ALL=C
umask 077

usage() {
    printf 'usage: %s <version> <bundle-version> <app-dir> <out-dir>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 4 ] || usage
version="$1"
bundle_version="$2"
app_dir="$3"
out_dir="$4"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
"$here/check-release-tag.sh" "v$version" validate >/dev/null
expected_bundle="$("$here/check-release-tag.sh" "v$version" bundle-version)"
[ "$bundle_version" = "$expected_bundle" ] || {
    printf 'bundle version does not match the release tag\n' >&2
    exit 1
}
[ -d "$app_dir" ] && [ -f "$app_dir/Contents/MacOS/treering" ] || {
    printf 'unsigned app bundle is missing\n' >&2
    exit 1
}

: "${APPLE_CERTIFICATE_P12_BASE64:?APPLE_CERTIFICATE_P12_BASE64 is required}"
: "${APPLE_CERTIFICATE_PASSWORD:?APPLE_CERTIFICATE_PASSWORD is required}"
: "${APPLE_NOTARY_ISSUER_ID:?APPLE_NOTARY_ISSUER_ID is required}"
: "${APPLE_NOTARY_KEY_ID:?APPLE_NOTARY_KEY_ID is required}"
: "${APPLE_NOTARY_KEY_P8_BASE64:?APPLE_NOTARY_KEY_P8_BASE64 is required}"
: "${APPLE_TEAM_ID:?APPLE_TEAM_ID is required}"

work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/treering-sign.XXXXXX")"
keychain="$work/treering-signing.keychain-db"
keychain_password="$(openssl rand -hex 24)"
created_keychain=0
original_keychains=()
while IFS= read -r line; do
    line="${line#"${line%%[![:space:]]*}"}"
    line="${line%\"}"
    line="${line#\"}"
    [ -n "$line" ] && original_keychains+=("$line")
done < <(security list-keychains -d user)

cleanup() {
    set +e
    if [ "$created_keychain" -eq 1 ]; then
        security delete-keychain "$keychain" >/dev/null 2>&1
    fi
    if [ "${#original_keychains[@]}" -gt 0 ]; then
        security list-keychains -d user -s "${original_keychains[@]}" >/dev/null 2>&1
    fi
    rm -rf "$work"
}
trap cleanup EXIT INT TERM

security create-keychain -p "$keychain_password" "$keychain"
created_keychain=1
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"

printf '%s' "$APPLE_CERTIFICATE_P12_BASE64" | base64 --decode > "$work/certificate.p12"
unset APPLE_CERTIFICATE_P12_BASE64
chmod 600 "$work/certificate.p12"
# Re-wrap the certificate in a temporary PKCS#12 whose passphrase is generated
# here. The Apple certificate passphrase is fed to openssl on stdin, never
# through its environment or in a command-line argument, and is not written to
# a file.
# Only the ephemeral generated passphrase reaches `security import -P`, which
# Apple's CLI requires for noninteractive use on this isolated signing job.
if ! printf '%s\n' "$APPLE_CERTIFICATE_PASSWORD" \
    | /usr/bin/openssl pkcs12 -in "$work/certificate.p12" \
        -passin stdin -nodes \
        -out "$work/certificate.pem" >/dev/null 2>"$work/openssl-decode.err"; then
    cat "$work/openssl-decode.err" >&2
    printf 'could not decode the certificate PKCS#12 payload\n' >&2
    exit 1
fi
unset APPLE_CERTIFICATE_PASSWORD
chmod 600 "$work/certificate.pem"
import_password="$(openssl rand -hex 24)"
if ! printf '%s\n' "$import_password" \
    | /usr/bin/openssl pkcs12 -export -in "$work/certificate.pem" \
        -out "$work/import.p12" -passout stdin \
        >/dev/null 2>"$work/openssl-export.err"; then
    cat "$work/openssl-export.err" >&2
    printf 'could not prepare the certificate for keychain import\n' >&2
    exit 1
fi
chmod 600 "$work/import.p12"
security import "$work/import.p12" -k "$keychain" -P "$import_password" \
    -T /usr/bin/codesign -T /usr/bin/security >/dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" \
    "$keychain" >/dev/null

if [ "${#original_keychains[@]}" -gt 0 ]; then
    security list-keychains -d user -s "$keychain" "${original_keychains[@]}"
else
    security list-keychains -d user -s "$keychain"
fi

identity="$(security find-identity -v -p codesigning "$keychain" \
    | awk -F'"' '/Developer ID Application/ {print $2; exit}')"
if [ -z "$identity" ]; then
    printf 'no Developer ID Application identity is available\n' >&2
    exit 1
fi
case "$identity" in
    *"($APPLE_TEAM_ID)") ;;
    *)
        printf 'Developer ID Application identity does not match the configured Team ID\n' >&2
        exit 1
        ;;
esac

printf '%s' "$APPLE_NOTARY_KEY_P8_BASE64" | base64 --decode > "$work/notary-key.p8"
unset APPLE_NOTARY_KEY_P8_BASE64
chmod 600 "$work/notary-key.p8"

helper="$app_dir/Contents/MacOS/treering-askpass"
codesign --force --timestamp --options runtime --sign "$identity" "$helper"
codesign --force --timestamp --options runtime --sign "$identity" "$app_dir"
codesign --verify --deep --strict --verbose=2 "$app_dir"

signature_details="$(codesign -d --verbose=4 "$app_dir" 2>&1)"
grep -q 'flags=.*runtime' <<<"$signature_details" || {
    printf 'app signature does not enable the hardened runtime\n' >&2
    exit 1
}
grep -q 'Timestamp=' <<<"$signature_details" || {
    printf 'app signature has no secure timestamp\n' >&2
    exit 1
}
signed_team="$(awk -F= '/^TeamIdentifier=/{print $2}' <<<"$signature_details")"
[ "$signed_team" = "$APPLE_TEAM_ID" ] || {
    printf 'signed app has an unexpected Team ID\n' >&2
    exit 1
}

notarize() {
    local path="$1" label="$2" result
    result="$work/notary-$label.json"
    if ! xcrun notarytool submit "$path" \
        --key "$work/notary-key.p8" \
        --key-id "$APPLE_NOTARY_KEY_ID" \
        --issuer "$APPLE_NOTARY_ISSUER_ID" \
        --wait --output-format json > "$result"; then
        cat "$result" >&2 || true
        return 1
    fi
    if ! grep -Eq '"status"[[:space:]]*:[[:space:]]*"Accepted"' "$result"; then
        cat "$result" >&2
        return 1
    fi
}

mkdir -p "$out_dir"
ditto -c -k --sequesterRsrc --keepParent "$app_dir" "$work/app-notarize.zip"
notarize "$work/app-notarize.zip" 'app'
xcrun stapler staple "$app_dir"
xcrun stapler validate "$app_dir"

stage="$work/dmg-stage"
mkdir -p "$stage"
ditto "$app_dir" "$stage/TreeRing.app"
ln -s /Applications "$stage/Applications"
cp "$repo/LICENSE" "$repo/NOTICE" "$repo/THIRD-PARTY-NOTICES.md" "$stage/"

dmg_name="TreeRing-${version}-macos-universal.dmg"
dmg="$out_dir/$dmg_name"
rm -f "$dmg" "$dmg.sha256"
hdiutil create -volname "TreeRing ${version}" -srcfolder "$stage" \
    -ov -format UDZO "$dmg" >/dev/null
codesign --force --timestamp --sign "$identity" "$dmg"
notarize "$dmg" 'dmg'
xcrun stapler staple "$dmg"
xcrun stapler validate "$dmg"
codesign --verify --verbose=2 "$dmg"

(
    cd "$out_dir"
    shasum -a 256 "$dmg_name" > "$dmg_name.sha256"
)
printf 'packaged signed and notarized DMG: %s\n' "$dmg_name"
