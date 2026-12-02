# Provenance — `treering-graph` clean-room implementation

## Scope and constraints

- Work was confined to an isolated clean-room crate. No application integration
  was attempted during design or implementation.
- No existing graph layout implementation, fixture, project note, or external
  online implementation was read.
- The crate is licensed `Apache-2.0` and contains no application configuration
  types.
- This public copy is adapted from the original clean-room record: absolute
  local paths, session identifiers, machine identifiers and internal process
  notes are omitted. The original record was not modified.

## Design and review

- The design was authored from a clean-room brief. It defines the public
  contract, lane rules, handcrafted acceptance cases, property invariants and
  the release benchmark in `graph-layout-spec.md`.
- Decision review read only the specification and the permitted brief and
  approved: exact caller row order; atomic rejection when a retained edge names
  an already-seen parent; pending unseen parents stay at the frontier; no
  reinterpretation.
- Implementation review read the specification, manifests, source, tests and
  benchmark. It corrected the even-sample median calculation, page cuts that
  cover the full history with repeated zero-row positions, and documentation of
  the 250 ms median performance target. Product source was not changed by that
  fix pass.

## Implementation record

- The handcrafted examples were written against the fixed public API and run red
  first (15 failed against `todo!()` stubs), then the layout was implemented and
  the checks ran green.
- Toolchain used for the clean-room validation: Rust 1.91.1, Cargo 1.91.1,
  macOS aarch64.
- Files authored: `Cargo.toml`, `src/lib.rs`, `src/layout.rs`,
  `tests/examples.rs`, `tests/properties.rs`, `benches/mixed_history_100k.rs`.
- No external Rust, `std`, `proptest`, web, article or graph implementation
  documentation was consulted. Cargo resolved and downloaded the declared
  `proptest` dependency; no source or documentation was manually read.

## Clean-room validation log

- `cargo fmt --all -- --check` — clean.
- `cargo test --locked` — 15/15 handcrafted examples passed; 3/3
  property/partition tests passed; 0 failures.
- `cargo clippy --all-targets --locked -- -D warnings` — no warnings.
- `cargo bench --locked -p treering-graph --bench mixed_history_100k` —
  100,000 rows, 852,803 segments, peak width 8; median sanity check passed;
  `performance_target: median<=250ms per case -> pass`.
  - `one_append`: 123.844 ms.
  - `1000_row_pages`: 150.558 ms.
- Product source SHA-256 at the end of the clean-room pass:
  - `src/lib.rs`: `94b13958886aefe8c7837771fa5c15982a04a044f8b58b11ab28ef425ba859d1`
  - `src/layout.rs`: `301bcc547e1f4ecffc8f713e69f79e319b9552aad16d2362531bfefdc48417df`

## Integration note

The source, handcrafted tests, property tests and benchmark were copied
byte-for-byte into `gpui/layout/`. The manifest is the only adapted file: it
uses the workspace package metadata, declares the benchmark, and replaces the
clean-room development dependency declaration with the workspace-resolved
`proptest` pin. No nested lockfile or build output was copied.
