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
  `ubuntu-latest` and the macOS check uses `macos-latest`. Self-hosted and
  Windows runners are forbidden for this repository, even if a global or
  inherited instruction says otherwise.
- CI must never require a manual approval, a GUI session, a physical device or a
  human acceptance step. This includes native, desktop, accessibility and
  platform checks.
- When a behavior needs an external effect, introduce a small injectable seam
  (an interface, a fake, a recorded fixture or a headless test app) and test the
  real logic through it. Do not replace a required check with an unverified
  claim.

## Workspace and build rules

- There is exactly one root Cargo workspace and one root `Cargo.lock`. Do not
  add a nested `[workspace]`, a nested lockfile or a second target directory.
- Crates are `treering-core`, `treering` and `treering-graph`. The core also
  builds the `treering-askpass` binary.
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
- The two required status contexts have the exact stable names `build-and-test`
  and `pr-title`. Do not rename them without updating the repository ruleset.
- `build-and-test` is the Linux hosted job that runs
  `cargo build --workspace --locked` and then
  `cargo test --workspace --locked`. `build-and-test-macos` runs the same
  locked workspace build and test on `macos-latest`.
- `cargo-deny` is an independent hosted job that runs
  `cargo deny check advisories licenses sources` against the repository
  `deny.toml` and committed `Cargo.lock`.
- `pr-title` is a separate job and workflow. It validates the title as data and
  never interpolates it into shell source.
- Do not add a self-hosted runner, a Windows runner or a manual gate.

## Pull request titles

Use Conventional Commits with a non-empty scope:

```text
<type>(<scope>)!: <subject>
```

Allowed types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`,
`build`, `ci`, `chore`, `revert`. The optional `!` marks a breaking change.
The subject must be non-empty printable ASCII with at least one English word.
The checker does not claim to detect language beyond ASCII and word shape.

## Licensing

TreeRing is Apache-2.0. All Cargo manifests must declare `Apache-2.0`. Do not add
a GPL-only, AGPL-only or otherwise incompatible dependency. Re-run
`cargo deny check advisories licenses sources` against the committed lockfile and
regenerate `THIRD-PARTY-NOTICES.md` when dependencies change. `NOTICE` contains the
verbatim MIT attribution for the Git Graph snapshot; keep it intact.
