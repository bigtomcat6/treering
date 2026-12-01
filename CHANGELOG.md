# Changelog

All notable changes to TreeRing are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- Replaced the derived Git Graph settings inventory with four typed native
  preference groups (`timeline`, `rows`, `search`, `discovery`) stored in
  `preferences-v1.json`. The legacy `settings.json` is never read or rewritten.
- Removed the legacy `.vscode` repository configuration-file reader and its
  import/export DTOs; native repository states and real Git configuration
  behavior remain.
- Renamed the graph request timestamp field to `timestampSource` and moved
  graph-option composition out of the pure layout crate.

## [0.1.0] - 2026-12-01

### Added

- Initial TreeRing source port with a single root Cargo workspace and one
  committed lockfile.
- `treering-core`: Git discovery and repository validation, graph/history reads,
  commit details and diffs, local write actions, project-tree and repository-name
  stores, settings, review state, avatars, askpass helper and process/watch
  safety boundaries.
- `treering-graph`: pure Rust graph layout, row generation, graph options and
  virtual-row geometry with retained golden fixtures.
- `treering`: GPUI desktop window, virtualized graph, details panel, find
  toolbar, project sidebar and local-action overlay.
- Retained contract and process fixtures used by the Rust test suite.
- Contribution, conduct and build documentation for the TreeRing project.
- Apache-2.0 project licensing, the upstream MIT notice and complete third-party
  license notices generated from the locked dependency graph.

### Changed

- Consolidated the former separate workspace into one root Cargo workspace.
- Renamed packages, binaries, environment variables, data namespaces and
  user-facing text to TreeRing.
- Kept the graph-layout, settings-model and legacy repository configuration-file
  read behavior compatible while removing obsolete product naming.
