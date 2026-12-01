# Contributing to TreeRing

TreeRing is a public repository. Treat every branch, commit, issue, test fixture
and workflow log as public: never commit secrets, private paths, personal email
addresses, customer data or material you do not have the right to publish.

Read `AGENTS.md` before changing code. It contains the repository's non-negotiable
runner, verification and no-manual-acceptance rules.

## Development setup

1. Install Rust 1.90 or newer, Git 2.47 or newer and Node.js.
2. Install the Linux build packages listed in `README.md` if you build on Linux.
3. Start from a clean `main` checkout and make a topic branch.

```sh
cargo build --workspace --locked
cargo test --workspace --locked
```

On macOS the default fixture executables are under `/opt/homebrew/bin`; on Linux
they are `/usr/bin`. Set `TEST_GIT` and `TEST_NODE` to absolute paths when your
installation differs. Tests that drive a window use GPUI's headless test
platform; unset `DISPLAY` and `WAYLAND_DISPLAY` for that suite.

## Before opening a pull request

Run the relevant checks locally:

```sh
cargo build --workspace --locked
cargo test --workspace --locked
cargo deny check licenses sources
actionlint .github/workflows/*.yml
.github/scripts/check-pr-title.test.sh
gitleaks detect --source . --no-git
```

Do not hide, skip or weaken a failing test. If a failure is environmental,
document the exact command, output and missing prerequisite in the pull request.
Do not claim a result you did not observe.

For behavior changes, add or update the focused test first, watch it fail,
then implement the smallest fix. Preserve the graph layout, settings model and
legacy repository configuration-file read behavior unless the change is part of
an approved task.

## Pull requests

Pull request titles use Conventional Commits:

```text
<type>(<scope>)!: <subject>
```

- `type` is one of `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`,
  `build`, `ci`, `chore`, `revert`.
- The scope is non-empty.
- `!` is optional and marks a breaking change.
- The subject is non-empty, printable ASCII, and contains at least one English
  word. The check validates ASCII and word shape; it does not claim to perform
  natural-language detection.
- The title is passed to the check as data, never interpolated into a shell
  command.

The title check runs on open, synchronize, reopen and edit events. Keep one
logical change per pull request. The repository squash-merges using the pull
request title.

## CI and runners

Only GitHub-hosted `ubuntu-latest` runners are allowed. Do not add a self-hosted
runner, even if another project or global default suggests one. CI must be fully
automated: do not add a manual approval, desktop-session, GUI or native
acceptance gate. Design injectable seams for anything a test needs to observe.

The two required status contexts are exactly `build-and-test` and `pr-title`.

## Licensing

Contributions are accepted under the Apache License, Version 2.0. By opening a
pull request you confirm you have the right to submit the contribution under
that license. Update `THIRD-PARTY-NOTICES.md` and `NOTICE` if you add a
dependency or copied material.
