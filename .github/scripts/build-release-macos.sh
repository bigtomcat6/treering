#!/usr/bin/env bash
# Compile both macOS architectures, lipo both binaries, and assemble the
# unsigned app bundle. Signing and notarization happen in a later job/script.
#
# Usage: build-release-macos.sh <version> <bundle-version> <app-dir>
set -euo pipefail
export LC_ALL=C

usage() {
    printf 'usage: %s <version> <bundle-version> <app-dir>\n' "${0##*/}" >&2
    exit 2
}
[ "$#" -eq 3 ] || usage
version="$1"
bundle_version="$2"
app_dir="$3"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
"$here/check-release-tag.sh" "v$version" validate >/dev/null
expected_bundle="$("$here/check-release-tag.sh" "v$version" bundle-version)"
if [ "$bundle_version" != "$expected_bundle" ]; then
    printf 'bundle version %s does not match tag version %s\n' "$bundle_version" "$version" >&2
    exit 1
fi
if ! [[ "$bundle_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    printf 'bundle version is not a canonical numeric version\n' >&2
    exit 1
fi
[ -n "$app_dir" ] && [ "$app_dir" != '/' ] || {
    printf 'refusing empty or root app directory\n' >&2
    exit 1
}

targets=(aarch64-apple-darwin x86_64-apple-darwin)
installed="$(rustup target list --installed)"
for target in "${targets[@]}"; do
    if ! grep -qx "$target" <<<"$installed"; then
        printf 'Rust target is not installed: %s\n' "$target" >&2
        exit 1
    fi
done

cd "$repo"
for target in "${targets[@]}"; do
    cargo build --release --locked --target "$target" \
        --package treering --package treering-core --bins
done

rm -rf "$app_dir"
mkdir -p "$app_dir/Contents/MacOS" "$app_dir/Contents/Resources"

for binary in treering treering-askpass; do
    lipo -create \
        -output "$app_dir/Contents/MacOS/$binary" \
        "target/aarch64-apple-darwin/release/$binary" \
        "target/x86_64-apple-darwin/release/$binary"
    chmod 755 "$app_dir/Contents/MacOS/$binary"
    arches="$(lipo -archs "$app_dir/Contents/MacOS/$binary")"
    for arch in arm64 x86_64; do
        if [[ " $arches " != *" $arch "* ]]; then
            printf '%s is missing the %s slice: %s\n' "$binary" "$arch" "$arches" >&2
            exit 1
        fi
    done
done

icon_work="$app_dir/icon.iconset"
python3 "$here/make-placeholder-icon.py" "$icon_work"
iconutil -c icns "$icon_work" -o "$app_dir/Contents/Resources/AppIcon.icns"
rm -rf "$icon_work"
[ -s "$app_dir/Contents/Resources/AppIcon.icns" ]

cat > "$app_dir/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleDisplayName</key><string>TreeRing</string>
    <key>CFBundleExecutable</key><string>treering</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundleIdentifier</key><string>io.github.bigtomcat6.treering</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleName</key><string>TreeRing</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>${bundle_version}</string>
    <key>CFBundleVersion</key><string>${bundle_version}</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
EOF

plutil -lint "$app_dir/Contents/Info.plist" >/dev/null
bundle_id="$(plutil -extract CFBundleIdentifier raw -o - "$app_dir/Contents/Info.plist")"
short_version="$(plutil -extract CFBundleShortVersionString raw -o - "$app_dir/Contents/Info.plist")"
build_version="$(plutil -extract CFBundleVersion raw -o - "$app_dir/Contents/Info.plist")"
[ "$bundle_id" = 'io.github.bigtomcat6.treering' ] || {
    printf 'unexpected bundle identifier: %s\n' "$bundle_id" >&2
    exit 1
}
[ "$short_version" = "$bundle_version" ] && [ "$build_version" = "$bundle_version" ] || {
    printf 'bundle version metadata is not canonical numeric input\n' >&2
    exit 1
}
if [[ "$short_version" == *-* ]] || [[ "$build_version" == *-* ]]; then
    printf 'bundle version metadata must not contain a prerelease suffix\n' >&2
    exit 1
fi

printf 'built unsigned app: %s (version %s, bundle %s)\n' "$app_dir" "$version" "$bundle_version"
