# AGENTS.md

This file is binding for automated agents and for anyone reviewing their work.

## Public repository and data hygiene

TreeRing is intended to become a public repository. Every commit, branch,
workflow log, fixture and test artifact must be safe to publish.

- Never store private material: credentials, tokens, private URLs, customer or
  employer data, internal hostnames, absolute home-directory paths, personal
  email addresses or unpublished plans.
- Do not read, copy or depend on private sibling directories or notes from an
  agent session. Source material is limited to the explicitly supplied snapshot
  and the public URL named in `NOTICE`.
- Use GitHub noreply identities for repository commits. Do not rewrite published
  history to hide a leak; stop and report it.
- Run secret and banned-marker scans over the working tree, the index and the
  complete local history before proposing publication.

## Runners and acceptance

- **Only GitHub-hosted runners are allowed.** Linux checks use
  `ubuntu-latest` and the macOS checks use `macos-latest`. The tag-only release
  workflow may additionally use GitHub-hosted `macos-15` for its macOS build,
  signing and verification jobs. Self-hosted and Windows runners are forbidden
  for this repository, even if a global or inherited instruction says otherwise.
- CI must never require a manual approval, a GUI session, a physical device or a
  human acceptance step. This includes native, desktop, accessibility and
  platform checks. A release is triggered by a tag the owner has already
  approved; do not add an environment reviewer, wait timer or approval job.
- When a behavior needs an external effect, introduce a small injectable seam
  (an interface, a fake, a recorded fixture or a headless test app) and test the
  real logic through it. Do not replace a required check with an unverified
  claim.

## Workspace and build rules

- There is exactly one root Cargo workspace and one root `Cargo.lock`. Do not
  add a nested `[workspace]`, a nested lockfile or a second target directory.
- Crates are `treering-core`, `treering` and `treering-graph`. The core also
  builds the `treering-askpass` binary.
- The root `Cargo.toml` `[workspace.package] version` is the single release
  version. A release pull request changes it and exactly the three matching
  `treering`, `treering-core` and `treering-graph` entries in `Cargo.lock`; no
  dependency version changes.
- Keep the graph layout, the settings model and the legacy repository
  configuration-file read behavior compatible. Changes there need focused tests
  and an explicit reason.
- Product identifiers are:
  - display name and window title: `TreeRing`;
  - bundle identifier: `io.github.bigtomcat6.treering`;
  - application data: `io.github.bigtomcat6.treering`;
  - find preferences: the application data `preferences-v1.json`;
  - previous find-specific data: `io.github.bigtomcat6.treering-find` (left
    untouched; never read, migrated, dual-written or deleted);
  - environment variables: the `TREERING_` prefix.
- There is no migration from an earlier product namespace. Do not add probing,
  copying or fallback reads for one.

## Verification

Run and report the real output of:

```sh
cargo build --workspace --locked
cargo test --workspace --locked
cargo deny check advisories licenses sources
actionlint .github/workflows/*.yml
.github/scripts/check-pr-title.test.sh
gitleaks detect --source . --no-git
```

The test suite needs Git 2.47 or newer and Node.js. Set `TEST_GIT` and
`TEST_NODE` only to absolute executables. Headless GPUI tests run with
`DISPLAY` and `WAYLAND_DISPLAY` unset.

Do not hide, skip, rename away or mark a failing test as ignored. If a check
cannot run, say which prerequisite is missing and what was not verified.

## Continuous integration

- The build workflow runs on `pull_request` and on pushes to `main`; the title
  workflow runs on `pull_request` (opened, synchronize, reopened, edited).
- The required status contexts have the exact stable names `build-and-test`,
  `build-and-test-macos`, `cargo-deny` and `pr-title`. Do not rename them
  without updating the repository ruleset.
- `build-and-test` is the Linux hosted job that runs
  `cargo build --workspace --locked` and then
  `cargo test --workspace --locked`. `build-and-test-macos` runs the same
  locked workspace build and test on `macos-latest`.
- `cargo-deny` is an independent hosted job that runs
  `cargo deny check advisories licenses sources` against the repository
  `deny.toml` and committed `Cargo.lock`.
- `pr-title` is a separate job and workflow. It validates the title as data and
  never interpolates it into shell source.
- `release.yml` runs only on creation of a `v*` tag in the canonical repository.
  It is the only workflow allowed to use an environment, Apple secrets or the
  `macos-15` release signing jobs. It must never be triggered by a pull request
  or `pull_request_target`.
- Do not add a self-hosted runner, a Windows runner or a manual gate. Do not add
  release-please, a release automation token, an automation environment, a
  long-lived release branch or auto-merge. A release starts as an ordinary
  conventional pull request that a maintainer merges manually after all
  required checks.
- Fork pull requests cannot reach a release: no workflow uses
  `pull_request_target`; pull-request workflows declare no `environment` and no
  `secrets.*`; and the tag workflow rejects non-canonical repositories and
  non-creation tag events.

## Pull request titles

Use Conventional Commits with a non-empty scope:

```text
<type>(<scope>)!: <subject>
```

Allowed types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`,
`build`, `ci`, `chore`, `revert`. The optional `!` marks a breaking change.
The subject must be non-empty printable ASCII with at least one English word.
The checker does not claim to detect language beyond ASCII and word shape.

## Releases

- Tags are the only release trigger and are immutable. Accepted forms are
  `v<major>.<minor>.<patch>` and `v<major>.<minor>.<patch>-rc.<n>`; the tag must
  point at the exact squash-merge commit of its merged release PR.
- The release PR is ordinary and conventional, with the exact title
  `chore(release): prepare v<version>` and base `main`. It updates the root
  workspace version and the three lockfile entries above, and regenerates the
  changelog with git-cliff (`cliff.toml`) from Conventional Commits. The first
  release covers the whole tagless history. Later sections start at the last
  stable tag and ignore RC tags, so a candidate and the following stable release
  both carry the full change set. Keep the curated `0.1.0` notes and never
  create a second heading for a version. See `docs/releasing.md`.
- All required checks must pass; the owner merges manually. Never enable
  auto-merge. After the squash merge, read the exact merged PR's
  `mergeCommit.oid` with `gh pr view`, require its exact title and `main` base,
  one parent and that same squash subject, and confirm that full SHA is still an
  ancestor of `origin/main` even when `main` has advanced. Present the tag and
  full SHA to the owner and stop; do not create the local tag or push until the
  owner approves both. Then reuse that exact SHA for one annotated tag and push
  only `refs/tags/<tag>:refs/tags/<tag>` with `--no-follow-tags`. Never push
  another ref, force, move, delete or recreate a tag.
- The release workflow alone creates or resumes the draft, uploads the expected
  assets, downloads them back, verifies them and publishes. Do not create a
  GitHub Release or draft by hand, upload assets, edit a published release or
  add an automation credential. The first candidate `v0.1.0-rc.1` is a
  prerelease and never latest; stable `v0.1.0` is the first normal release and
  becomes latest.
- Packaging is tag-aware: the workflow refuses a tag that does not match every
  workspace package version, artifact names carry the full tag version, and the
  macOS bundle uses the numeric stable version without `-rc.<n>`.
- The owner-created `release` environment is tag-only (`v*`) and holds the six
  Apple inputs. Do not recreate it, add branch rules, or collect, copy, log or
  rotate their values. The workflow reads them as secrets; the three
  non-sensitive identifiers may be variables only when the workflow has a
  fallback. Certificate, password and `.p8` payloads stay secrets supplied by
  file or stdin, never command-line arguments.
- Recovery keeps the tag and draft. Rerun failed jobs only while the needed
  build artifacts are retained; after artifact expiry, rerun the entire
  workflow. Never reuse the version of a protected tag or replace a published
  release.

## Licensing

TreeRing is Apache-2.0. All Cargo manifests must declare `Apache-2.0`. Do not add
a GPL-only, AGPL-only or otherwise incompatible dependency. Re-run
`cargo deny check advisories licenses sources` against the committed lockfile and
regenerate `THIRD-PARTY-NOTICES.md` when dependencies change. `NOTICE` contains the
verbatim MIT attribution for the Git Graph snapshot; keep it intact.
