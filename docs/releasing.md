# Releasing TreeRing

Operator runbook for the public `bigtomcat6/treering` repository. Only the
owner, or a maintainer the owner names, starts a release. The owner approves the
version, exact commit, tag creation and tag push in writing. Never put secrets,
credentials or private paths in this file, a commit, an issue or a workflow log.

## Rules

Tags are the only release trigger and are immutable. Accepted forms are
`v<major>.<minor>.<patch>` and `v<major>.<minor>.<patch>-rc.<n>`.

`Cargo.toml` `[workspace.package] version` equals the tag without `v`, including
`-rc.<n>`. Never force, move, delete or recreate a tag. `v0.1.0-rc.1` is the
first candidate and a prerelease, never latest; stable `v0.1.0` is the first
normal release and becomes latest.

The owner has already created and owns the `release` environment. It is
tag-only (`v*`), has no branch rules and holds exactly these six inputs. Do not
recreate it, add branch rules or reviewers, or copy or log the values.

| Name | Kind |
| --- | --- |
| `APPLE_CERTIFICATE_P12_BASE64` | Secret; Developer ID Application certificate and private key |
| `APPLE_CERTIFICATE_PASSWORD` | Secret; password for that `.p12` |
| `APPLE_NOTARY_ISSUER_ID` | Non-sensitive identifier; App Store Connect issuer ID |
| `APPLE_NOTARY_KEY_ID` | Non-sensitive identifier; App Store Connect notary key ID |
| `APPLE_NOTARY_KEY_P8_BASE64` | Secret; notary API `.p8` key |
| `APPLE_TEAM_ID` | Non-sensitive identifier; Apple Developer team ID |

The workflow reads the certificate, password and `.p8` as `secrets.*`; the
three non-sensitive identifiers may come from `vars.*` with a secret fallback.
Operator-supplied certificate, password and `.p8` values are never command-line
arguments or logs: the certificate password is consumed on stdin and the key
material only from private temporary files. Apple's `security import` requires
`-P` for noninteractive use, so the isolated signing job passes only a freshly
generated ephemeral keychain-import passphrase there.

`main` requires a pull request with `build-and-test` and `pr-title`; keep
auto-merge off. There is no release-please workflow, release-automation
environment or stored release-automation token; do not add one. Fork pull
requests have no path to a secret or the release environment.

## Prepare the release pull request

### 1. Choose the version and base

```sh
tag=v0.1.0-rc.1
version="${tag#v}"
last_stable="$(git tag --list 'v*' --merged HEAD --sort=-v:refname |
  grep -Ev -- '-rc\.[0-9]+$' | head -n1 || true)"
test -z "$(git tag --list "$tag")"
```

The base is the last stable tag, never an RC, so stable notes include everything
that was in the candidate.

### 2. Bump the workspace version and lockfile

Set only the root `Cargo.toml` version, then update the lockfile without moving
dependencies:

```toml
[workspace.package]
version = "0.1.0-rc.1"
```

```sh
cargo update --workspace --offline
test "$(git diff -U0 -- Cargo.lock | grep -c '^[+-]version = ' || true)" -eq 6
git diff --stat -- Cargo.toml Cargo.lock
```

The diff must change that one version and exactly the `treering`,
`treering-core` and `treering-graph` entries in `Cargo.lock`; no dependency,
addition or removal. Six changed version lines means three old and three new. Do
not use plain `cargo update`.

### 3. Generate the CHANGELOG section

With git-cliff 2.x and the committed `cliff.toml`:

```sh
if [ -n "$last_stable" ]; then
  git-cliff "$last_stable..HEAD" --tag "$tag" --strip header \
    --output "/tmp/treering-$version.md"
else
  git-cliff --tag "$tag" --strip header --output "/tmp/treering-$version.md"
fi
```

Use the stable range, not `--unreleased`, so an RC does not cut the stable
section short. Merge the result into `CHANGELOG.md`:

- First stable `0.1.0`: merge into the existing `## [0.1.0]`, keep every curated
  bullet and exactly one heading, and place it above any RC sections.
- First candidate: prepend `## [0.1.0-rc.1]` above the `## [0.1.0]` placeholder
  and leave the placeholder intact.
- Later releases: prepend above the previous release; never duplicate a version
  heading.

### 4. Open and merge the pull request

```sh
git switch -c "release/$tag"
git add Cargo.toml Cargo.lock CHANGELOG.md
git commit -m "chore(release): prepare $tag"
git push --set-upstream origin "release/$tag"
gh pr create --repo bigtomcat6/treering --base main --head "release/$tag" \
  --title "chore(release): prepare $tag" --body "Release $tag."
```

The base is `main`; the title is exactly the title the `pr-title` check
validates. Wait for all required checks. Do not enable auto-merge. The owner
squash-merges manually and, in the squash-merge dialog, sets the squash commit
subject to exactly `chore(release): prepare $tag`, removing any `(#<pr>)` suffix
GitHub adds; the release workflow requires that exact subject and a single-parent
commit.

## Verify the merge, approve, then tag

Read the exact merged release PR, not the current tip of `main` (`main` may
advance before tagging; the release commit must stay an ancestor):

```sh
set -euo pipefail
tag="v$version"
title="chore(release): prepare $tag"
repo="bigtomcat6/treering"

pr="$(TITLE="$title" gh pr list --repo "$repo" --base main --state merged \
  --head "release/$tag" \
  --json number,title,baseRefName,isDraft,isCrossRepository \
  --jq '
    [.[] | select(.title == env.TITLE and .baseRefName == "main"
      and (.isDraft | not) and (.isCrossRepository | not))]
    | if length == 1 then .[0].number else error("expected one release PR") end')"
sha="$(TITLE="$title" gh pr view "$pr" --repo "$repo" \
  --json title,baseRefName,state,isDraft,isCrossRepository,mergeCommit \
  --jq '
    if .title == env.TITLE and .baseRefName == "main" and .state == "MERGED"
       and (.isDraft | not) and (.isCrossRepository | not)
    then .mergeCommit.oid // error("no merge commit")
    else error("not the merged release PR") end')"

[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || { echo 'bad merge SHA' >&2; exit 1; }
git fetch --no-tags origin +refs/heads/main:refs/remotes/origin/main
git cat-file -e "$sha^{commit}"
git merge-base --is-ancestor "$sha" refs/remotes/origin/main
subject="$(git show -s --format='%s' "$sha")"
test "$subject" = "$title"
test "$(git show -s --format='%P' "$sha" | wc -w | tr -d ' ')" -eq 1
printf '%s %s\n' "$tag" "$sha"
```

The subject must equal the title exactly; one parent proves the squash merge. Any
failure here means stop; do not create the tag or rewrite `main`. Present the tag
and full SHA to the owner:

```text
v0.1.0-rc.1  <full squash-merge SHA>
```

**Stop.** Do not create the tag or push until the owner approves both. Do not
create a GitHub Release or draft by hand.

After approval, reuse that exact SHA:

```sh
set -euo pipefail
test -z "$(git tag --list "$tag")"
git tag -a "$tag" "$sha" -m "TreeRing $tag"
git push --no-follow-tags origin "refs/tags/$tag:refs/tags/$tag"
remote_sha="$(gh api "repos/bigtomcat6/treering/commits/$tag" --jq .sha)"
test "$remote_sha" = "$sha"
printf 'remote tag=%s sha=%s\n' "$tag" "$remote_sha"
```

The explicit refspec plus `--no-follow-tags` pushes exactly one ref regardless
of local push defaults. The last check must confirm the remote tag resolves to
`$sha`. If a tag ruleset rejects the push, stop; do not force, delete or recreate
the tag.

## Release workflow contract

The creation of a `v*` tag in `bigtomcat6/treering` is the only trigger.
Force-updated and deleted tags are rejected. The workflow validates the tag,
the immutable event commit, tag-to-commit resolution, ancestry from `main`, a
single parent and the exact release title, and that every workspace package
version matches the tag. `check-release-pr.sh` also proves the commit is the
exact merge commit of a merged `main` release PR with that title.

- Linux release build and verification use hosted `ubuntu-latest`; macOS
  release build, signing and verification use hosted `macos-15`. Pull-request
  CI uses `macos-latest`.
- Artifacts are `TreeRing-<version>-linux-x86_64.tar.gz` and
  `TreeRing-<version>-macos-universal.dmg` with `.sha256` files. Names carry the
  full tag version; the macOS bundle uses the numeric stable version.
- The macOS app is universal `arm64`/`x86_64`, identifier
  `io.github.bigtomcat6.treering`, signed with Developer ID Application, hardened
  runtime, notarized and stapled; the DMG is signed, notarized and stapled too.
- The workflow alone owns the draft: it creates or resumes it, uploads only the
  four expected assets, downloads them back, verifies checksums, identity and
  manifest, and publishes only after both read-only verifiers pass. Unexpected
  assets, a replaced release id, a moved tag or an already published release are
  hard failures.
- An `-rc.<n>` tag is a prerelease and never latest; a stable tag becomes latest.
- There is no manual approval gate inside the workflow; the owner's approval
  before the tag push is the boundary.

Do not run `gh release create`, create or edit a draft, upload assets by hand,
edit a published release, or add a stored automation credential.

## Post-publication checks

```sh
tag="v0.1.0-rc.1"
gh release view "$tag" --repo bigtomcat6/treering \
  --json isDraft,isPrerelease,assets,url
gh release download "$tag" --repo bigtomcat6/treering --dir ./release-assets
```

It must not be a draft; an RC must be a prerelease and a stable release must
not be. The archive, DMG and both checksum files must be present and match.

The workflow verifies Linux headlessly and the macOS signature, notarization,
stapling and Gatekeeper assessment. A real desktop launch is a manual check, not
CI acceptance; do not strip the quarantine attribute. A failed launch blocks the
next stable release but is not a workflow gate.

## Recovery

Keep the tag and draft; rerun the workflow instead of creating a new tag:

```sh
gh run list --repo bigtomcat6/treering --workflow release.yml
```

A failed-jobs-only rerun is safe only while the build artifacts it needs are
still retained:

```sh
gh run rerun <run-id> --repo bigtomcat6/treering --failed
```

The workflow's build artifacts expire after two days. If an artifact expired or
a rerun reports a missing artifact, rerun the entire workflow, not only failed
jobs:

```sh
gh run rerun <run-id> --repo bigtomcat6/treering
```

A full rerun rebuilds every artifact, resumes the same draft, replaces only the
four expected draft assets, downloads them back and rechecks every checksum
before publishing. Update a rotated environment input and rerun; no new tag is
needed.

Never force, move, delete or recreate a tag. Never delete or replace a published
release, and never use `--clobber` after publication. Stop and cut a new `rc.N`
or patch release after owner approval if validation fails on the tag, commit or
pull-request contract, the draft is missing, mismatched or replaced, or a
published release is incomplete. Do not reuse the old version.

## Go/no-go checklist

- [ ] Owner approved the version, exact commit, tag creation and push.
- [ ] Release PR has the exact title `chore(release): prepare v<version>`,
      targets `main`, passed all required checks and was squash-merged without
      auto-merge with the same exact subject and one parent.
- [ ] `Cargo.toml` and `Cargo.lock` contain only the three workspace package
      version changes.
- [ ] `CHANGELOG.md` has one heading for the version, generated groups and every
      curated note.
- [ ] The merged PR's `mergeCommit.oid` is still an ancestor of `origin/main`.
- [ ] Only `refs/tags/v<version>` was pushed with `--no-follow-tags`.
- [ ] No release or draft was created by hand and no automation credential exists.
- [ ] `release` remains tag-only (`v*`) with the six agreed inputs.
- [ ] Fork pull requests have no path to a secret or release.
