# TreeRing

TreeRing is a native desktop commit-graph browser for Git repositories, written
in Rust and rendered with GPUI. It is an independent application; it does not
import another project's history, icons, or release pipeline.

The current tree is the Rust source port: a read/write Git core, a pure graph
layout crate, and a GPUI desktop app. Packaging, installers, notarization and
platform release acceptance are not part of this repository yet.

## What is here

- **Commit graph** — GPUI-owned fixed-row virtualization and painting over
  streaming lane geometry, with ref badges and keyboard navigation for
  arbitrarily long histories.
- **Commit details** — changed-file lists, bounded patches and review state.
- **Find** — commit search, parent/child jumps, branch/remote/tag filters and
  persisted display options in the one application preferences store.
- **Project sidebar** — project folders, repository discovery, repository names,
  scans, drag admission and isolated project stores.
- **Preferences** — four typed TreeRing-native groups (`timeline`, `rows`,
  `search`, `discovery`) in `preferences-v1.json`. The historical Git Graph
  settings inventory, legacy `.vscode` repository file read/import/export and
  their DTOs are intentionally not implemented.
- **Local actions** — context menus, confirmation, single-flight execution,
  cancellation, progress and trusted results for local Git write operations.
- **Security boundaries** — strict read-only discovery paths, process-group
  cancellation, bounded output, symlink-refusing file operations and tests for
  the failure paths.

## Workspace

One root Cargo workspace owns all crates and one `Cargo.lock`:

| Path | Package | Role |
| --- | --- | --- |
| `core/` | `treering-core` | Git discovery, reads, writes, preferences and services; also builds the `treering-askpass` helper |
| `gpui/` | `treering` | GPUI desktop binary and library |
| `gpui/layout/` | `treering-graph` | Pure streaming graph layout geometry (no UI or virtualization) |

There are no nested workspaces or nested lockfiles. Fixed-row windowing,
clipping, paint budgets and viewport scrolling live in `gpui/src/graph`; the
layout crate only turns caller-ordered commits into rows and line segments.

## Requirements

- Rust **1.90** or newer (edition 2024).
- Git **2.47** or newer on `PATH` or at a supported system location.
- Node.js for the process-fixture tests.
- A graphical session to run the app. Headless tests do not need one.

On Debian/Ubuntu, the CI build uses:

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config \
  libfreetype-dev libfontconfig1-dev \
  libx11-dev libx11-xcb-dev libxcb1-dev libxcb-render0-dev \
  libxcb-shape0-dev libxcb-xfixes0-dev \
  libxkbcommon-dev libxkbcommon-x11-dev \
  libwayland-dev libvulkan-dev libegl1-mesa-dev libgl1-mesa-dev \
  libssl-dev openssh-client unzip nodejs
```

## Build and test

```sh
cargo build --workspace --locked
cargo test --workspace --locked
```

`TEST_GIT` and `TEST_NODE` may point at absolute executables when the defaults
for the host are not the ones under test. The fixture Git must be **2.47** or
newer. Run the headless suite with `DISPLAY` and `WAYLAND_DISPLAY` unset.

Run the desktop app:

```sh
cargo run -p treering --locked
```

Without an argument, TreeRing loads the saved project folders and shows them in
the sidebar. A path argument registers that folder as a project, scans it and
opens the repository only when the folder itself is the repository root:

```sh
cargo run -p treering --locked -- /path/to/folder-or-repository
```

## Identifiers and data locations

- Display name and window title: **TreeRing**
- Bundle identifier: `io.github.bigtomcat6.treering`
- Application data: `io.github.bigtomcat6.treering`
- Find preferences: the application data `preferences-v1.json` (shared with
  the sidebar and graph display settings)
- Environment variables owned by TreeRing use the `TREERING_` prefix.

The previous `io.github.bigtomcat6.treering-find` directory is intentionally
left untouched: TreeRing does not read, migrate, dual-write or delete it.
Customizations made there must be reapplied in the unified preferences.

TreeRing does not migrate or probe data from an older product namespace. A
fresh namespace is intentional.

## Continuous integration

CI runs on GitHub-hosted `ubuntu-latest` runners only. Self-hosted runners are
forbidden for this repository. The two required contexts are exactly
`build-and-test` and `pr-title`. `build-and-test` runs the locked workspace
build and test suite in one job; `pr-title` is a separate automated workflow
that validates the pull-request title. No step needs a desktop session or
manual interaction.

## License

TreeRing is licensed under the Apache License, Version 2.0. See `LICENSE`.
The derivation and the original MIT notice for the upstream source snapshot
are in `NOTICE`. Complete third-party license texts are in
`THIRD-PARTY-NOTICES.md`.
