# GPUI architecture

`gpui/` contains two crates in the repository's single root Cargo workspace:

- `src/` — the `treering` GPUI binary and library. `view.rs` is the window
  layout only; `graph/` owns the commit graph, `app_state.rs` the shared
  per-window state, `jobs.rs` the cancellable worker path, and `data.rs` the
  read-only core adapter.
- `layout/` — the `treering-graph` crate: pure streaming graph layout geometry.
  It is settings-free and has no GPUI, windowing or virtualization dependency;
  `gpui/src/graph` owns fixed-row viewport windows, clipping and paint budgets.

## Window and mounts

`view::WindowView` creates one `Entity<AppState>`, calls `mounts::Mounts::build`,
and then creates one `graph::GraphView`. The layout is:

1. toolbar (top; an occupied toolbar reserves 36 px from the graph list and an
   empty one reserves 0),
2. shrinkable sidebar / graph / detail row,
3. overlay, painted last through GPUI `deferred`.

`src/mounts.rs` is the only registration table. It has separate sidebar,
detail, toolbar and overlay blocks. A feature module exposes:

```rust
pub(super) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView;
```

and is registered with exactly one statement per mount:

```rust
mount!(detail, "features/sample_panel/mod.rs", state, window, cx);
```

The private macro expands that line into a locally scoped
`#[path = "…"] mod feature` plus `feature::mount(...)`. Each invocation has its
own module scope: a feature needs only files in its directory and that one
registration line. Do not add a second `mod`/export, edit a registry, load
plugins dynamically, or insert an empty placeholder panel. An unoccupied mount
is `None` and contributes no size, focus target or hit target. The test-only
`features/sample_panel` is registered under `cfg(test)` with the same one-line
detail entry and is never a production panel.

## AppState contract

`AppState` is one entity per window. It owns the requested `PathBuf` (never
reconstructed from a display string), the repo epoch, the full selected OID and
selection epoch, the graph request and graph revision, the published
`Arc<RepoGraph>`, and the shared `Jobs` handle. Panels keep their own entity and
feature-specific state (progress, dialogs, filters) in their own module; they
communicate with the graph only through `AppState`, never through another
panel's entity.

Read through getters. Mutate only through:

- `open_repo(path, cx)` — new repo: clears graph/selection, advances repo and
  graph revisions together; same path is a no-op.
- `refresh_graph(cx)` — invalidates the snapshot and advances the graph
  revision; the previous OID is retained until publication.
- `set_graph_query(query, cx)` — replaces the request, invalidates the snapshot
  and advances the graph revision; also retains the OID until publication.
- `select_row(graph_revision, row, cx)` — resolves the OID in the current
  snapshot and rejects stale revisions or out-of-range rows. An unchanged OID
  does not notify.
- `publish_graph(graph_revision, graph, cx)` — gates on revision, then
  atomically publishes the snapshot and selection: keep the previous OID when
  it still exists, select the first row otherwise, and select nothing for an
  empty graph. Selection epoch advances only when its OID changes.
- `set_graph_display(display, cx)` — row author/date toggles and the UTC
  formatter; notifies without a core reload.

`(repo_epoch, selection_epoch)` identifies commit-scoped work across an
away/back selection; the graph revision also covers refreshes where repo and OID
are unchanged.

Create one retained `cx.observe(&state, …)` subscription in a panel. On a
notification, compare the graph/selection epochs, look up a changed OID at most
once, and never write selection back from an observer. `GraphView` keeps only a
derived selected index; row and key selection call `select_row` stamped with the
rendered revision and then ensure visibility/notify locally so a same-OID scroll
still redraws.

`AppState` emits the typed `ContextTarget` event
(`repo_epoch`, `graph_revision`, full commit OID, optional exact raw ref name,
pointer position). Row and badge right-mouse hooks forward through `AppState`
only; a badge consumes the duplicate bubbled row event. Stale revisions and
ref/commit identities that are no longer in the snapshot are rejected. Emitting
a target never changes selection and renders no menu or action.

## Jobs and stale results

`Jobs` is a cloneable `Rc<RefCell<_>>` shutdown owner app-wide. Each
independently replaceable operation keeps a `JobSlot`. `JobSlot::start` first
invalidates the previous slot, spawns a named OS thread with
`std::sync::mpsc`, and retains a GPUI foreground receiver task. Only `Send`
inputs/outputs and a core `CancelToken` reach the worker; delivery goes through
the owner's weak entity on the UI thread, including deferred launch failure.

- `request_cancel()` signals the worker but allows a current terminal result.
- `invalidate()` signals and drops the receiver task, including a deferred
  launch-failure delivery; starting a new job calls it first, and slot drop
  invalidates. A launch failure that cannot start a worker is retained in the
  same receiver slot, so replacement or drop cancels it before it can fire.
- `Jobs::cancel()` marks shutdown, forbids new starts/delivery, and signals every
  registered worker, including superseded ones. `wait()` polls asynchronously;
  `join_after_exit()` joins only after the GPUI event loop returns. Never join or
  hold a `RefCell` borrow across an await or inside a UI callback.

The caller captures its repo/query/selection keys before starting work and
rechecks them against live `AppState` before any success, failure, selection or
perf effect on delivery. Both stale success and stale failure are therefore
harmless; a current worker failure/disconnect still reaches the error state
rather than leaving a loading spinner.

## Shared widgets

`src/widgets/` holds reusable, presentation-only interface primitives: modal,
confirm dialog, button, checkbox, radio group, select, text input, secret input,
multi-select list, stepper and banner. Widgets own no repository state, start
no core jobs and never call `run_action`; a feature owns its own state and
passes values and callbacks in. Stateful widgets are GPUI entities so a feature
can read them after an interaction; stateless widgets are builders.

Keyboard and focus conventions are shared across every widget:

- `Enter` activates a focused button and the default button of a modal.
- `Escape` cancels the active modal or closes an open select.
- `Tab` and `Shift-Tab` cycle focus inside a modal and wrap at the ends.
- A modal paints a full-window occluding backdrop, so clicks never reach the
  graph or panels below it. `Modal::open_at_with_return_focus` and
  `ConfirmDialog::open_at_with_return_focus` require a focus handle to restore
  on dismissal. Graph consumers must pass the mounted graph's focus handle,
  even if a different control opened the dialog. Use `hide` to dismiss and
  restore focus; hiding an already closed dialog leaves focus unchanged.

`TextInput` is the canonical single-line and multi-line text field. It keeps
the same IME composition, selection and cursor model as the original actions
text field. `SecretInput` wraps it in masked mode: the cleartext never renders,
`Debug`/`Display` are redacted, and only `SecretInput::take` returns the secret,
zeroing the backing allocation immediately. The actions feature keeps its
existing behavior through a thin compatibility shim at
`features/actions/text_field.rs`.

Adding a new widget follows three rules:

1. Put it in its own file under `src/widgets/` and re-export it from
   `src/widgets/mod.rs`.
2. Document keyboard, focus and accessibility behavior in the module header.
3. Add headless coverage in `tests/widgets.rs`; do not add cases to another
   task's test file.
