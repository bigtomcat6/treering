#!/usr/bin/env bash
# Regression tests for transfer-release-assets.sh with a stateful fake `gh`.
# The matching-digest case proves a non-null API digest is compared without
# JSON quoting; the mismatch case proves it fails closed.
set -euo pipefail
export LC_ALL=C
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
transfer="$here/transfer-release-assets.sh"
work="$(mktemp -d "${TMPDIR:-/tmp}/treering-transfer-test.XXXXXX")"
trap 'rm -rf "$work"' EXIT
pass=0
fail=0

tag='v1.2.3-rc.1'
version='1.2.3-rc.1'
bundle='1.2.3'
commit='0123456789abcdef0123456789abcdef01234567'
dmg="TreeRing-${version}-macos-universal.dmg"
tar="TreeRing-${version}-linux-x86_64.tar.gz"

mkdir -p "$work/bin" "$work/state/files" "$work/input/macos" "$work/input/linux"
printf 'dmg bytes\n' > "$work/input/macos/$dmg"
printf 'tar bytes\n' > "$work/input/linux/$tar"
(
    cd "$work/input/macos"
    sha256sum "$dmg" > "$dmg.sha256"
)
(
    cd "$work/input/linux"
    sha256sum "$tar" > "$tar.sha256"
)

cat > "$work/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${GH_CALLS:?}"
state="${FAKE_STATE:?}"
case "$*" in
    *"/releases?per_page=100"*)
        jq -c '[ [ . ] ]' "$state/release.json"
        ;;
    *"--method POST"*"https://uploads.github.com"*)
        input=''
        previous=''
        name=''
        for argument in "$@"; do
            if [ "$previous" = '--input' ]; then input="$argument"; fi
            case "$argument" in
                *'assets?name='*) name="${argument##*assets?name=}" ;;
            esac
            previous="$argument"
        done
        [ -n "$input" ] && [ -n "$name" ] || exit 1
        id="$(cat "$state/next-id")"
        echo "$((id + 1))" > "$state/next-id"
        cp "$input" "$state/files/$id"
        size="$(wc -c < "$input" | tr -d ' ')"
        sha="$(sha256sum "$input" | awk '{print $1}')"
        digest="${FAKE_DIGEST:-sha256:$sha}"
        jq --arg name "$name" --argjson id "$id" --argjson size "$size" \
            --arg digest "$digest" \
            '.assets += [{name: $name, id: $id, size: $size, digest: $digest, state: "uploaded"}]' \
            "$state/release.json" > "$state/release.next"
        mv "$state/release.next" "$state/release.json"
        jq -n --arg name "$name" --argjson id "$id" --argjson size "$size" \
            --arg digest "$digest" \
            '{name: $name, id: $id, size: $size, digest: $digest, state: "uploaded"}'
        ;;
    *"--method DELETE"*"/releases/assets/"*)
        url=''
        for argument in "$@"; do
            case "$argument" in */releases/assets/*) url="$argument" ;; esac
        done
        id="${url##*/}"
        jq --argjson id "$id" '.assets |= map(select(.id != $id))' \
            "$state/release.json" > "$state/release.next"
        mv "$state/release.next" "$state/release.json"
        rm -f "$state/files/$id"
        ;;
    *"-H Accept"*"/releases/assets/"*)
        url=''
        for argument in "$@"; do
            case "$argument" in */releases/assets/*) url="$argument" ;; esac
        done
        id="${url##*/}"
        cat "$state/files/$id"
        ;;
    *"/git/ref/tags/"*)
        cat "$state/tag-ref.json"
        ;;
    *"/releases/"*)
        cat "$state/release.json"
        ;;
    *) exit 1 ;;
esac
EOF
chmod +x "$work/bin/gh"

reset_state() {
    jq -n --arg tag "$tag" '{
        id: 101, tag_name: $tag, target_commitish: "main", draft: true,
        prerelease: true, assets: []
    }' > "$work/state/release.json"
    jq -n --arg tag "$tag" --arg commit "$commit" '{
        ref: ("refs/tags/" + $tag),
        object: {type: "commit", sha: $commit}
    }' > "$work/state/tag-ref.json"
    echo 1 > "$work/state/next-id"
    rm -f "$work/state/files"/*
    rm -rf "$work/output"
}

run_transfer() {
    local expected="$1" digest="$2"
    rm -f "$work/calls" "$work/stdout" "$work/stderr"
    local rc=0
    set +e
    PATH="$work/bin:$PATH" \
        FAKE_STATE="$work/state" \
        FAKE_DIGEST="$digest" \
        GH_CALLS="$work/calls" \
        GITHUB_REPOSITORY='bigtomcat6/treering' \
        GH_TOKEN='unit-test-token' \
        "$transfer" "$tag" "$commit" "$version" "$bundle" true \
        "$work/input" "$work/output" > "$work/stdout" 2> "$work/stderr"
    rc=$?
    set -e
    if [ "$expected" = pass ]; then
        if [ "$rc" -ne 0 ]; then
            printf 'FAIL (expected transfer pass)\n' >&2
            cat "$work/stderr" >&2
            fail=$((fail + 1))
            return
        fi
        if ! jq -e '(.assets | length) == 4 and all(.assets[]; .digest != null and (.digest | startswith("sha256:")))' \
            "$work/output/release-manifest.json" >/dev/null; then
            printf 'FAIL: non-null digest was not retained in the transfer manifest\n' >&2
            cat "$work/output/release-manifest.json" >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    else
        if [ "$rc" -eq 0 ] || [ -e "$work/output/release-manifest.json" ]; then
            printf 'FAIL (expected digest rejection)\n' >&2
            cat "$work/stderr" >&2
            fail=$((fail + 1))
            return
        fi
        pass=$((pass + 1))
    fi
}

reset_state
run_transfer pass ''
reset_state
run_transfer fail 'sha256:deadbeef'

printf 'release transfer contract: %s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
