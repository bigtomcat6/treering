# GPUI architecture

`gpui/` contains two crates in the repository's single root Cargo workspace:

- `src/` — the `treering` GPUI binary and library. `view.rs` is the window
  layout only; `session.rs` owns the one application-wide core `Service`,
  `graph/` owns the commit graph, `app_state.rs` the shared per-window state,
  `jobs.rs` the cancellable worker path, and `data.rs` the graph-page adapter.
- `layout/` — the `treering-graph` crate: pure streaming graph layout geometry.
  It is settings-free and has no GPUI, windowing or virtualization dependency;
  `gpui/src/graph` owns fixed-row viewport windows, clipping and paint budgets.

## Window and mounts

`view::WindowView` creates one `Entity<AppState>`, calls `mounts::Mounts::build`,
and then creates one `graph::GraphView`. The layout is:

1. toolbar (top; an occupied toolbar reserves 36 px from the graph list and an
   empty one reserves 0),
2. shrinkable sidebar / graph / detail row,
3. overlay layers, painted last through GPUI `deferred` in registration order:
   each later entry paints above the earlier ones.

`src/mounts.rs` is the only registration table. It has separate sidebar,
detail, toolbar and overlay blocks. Overlays are an ordered collection rather
than a single slot: a line registers below the lines after it, so a
keyboard-owning modal registers last. A feature module exposes:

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
is `None` (or an empty overlay collection) and contributes no size, focus
target or hit target. The test-only
`features/sample_panel` is registered under `cfg(test)` with the same one-line
detail entry and is never a production panel.

## Core session

`session::CoreSession` is the one application-wide owner of the core `Service`.
The launch `JobSlot` builds it on a worker, then the window installs it and
mounts its panels on the foreground. It binds the application data
directory `io.github.bigtomcat6.treering` and takes the writer lock before binding
any store.

- `StorageMode::Writable` — this process owns the writer lock. Preferences, the
  project store, review state and repository state are available through the
  one service.
- `StorageMode::ReadOnly` — another instance owns the lock. The service is
  bound through `bind_data_dir_read_only` and
  `bind_project_tree_paths_read_only`; saved projects and repositories remain
  readable, while every mutation (registration, scan publication, expansion,
  settings save, action write, review touch or migration) is refused. No file
  is created, migrated or quarantined in this mode.
- A lock permission failure, a corrupt store or a missing `HOME` is a separate
  `SessionError`, never presented as lock contention.

The session installs the process `UserEnv`, the askpass broker beside the
executable and one core `Notifier`. Core notices arrive on a worker thread; the
window drains them on the GPUI foreground executor and emits typed events on the
UI thread. `CoreSession::preferences` and `update_preferences` are the only
preferences handle; the find toolbar, sidebar depth and display controls all use
it. The previous `io.github.bigtomcat6.treering-find` directory is inert and is
never read, migrated, dual-written or deleted; old customizations must be
reapplied.

### Repository and graph reads

Opening a repository goes through the project registry:
The project tree's worker uses its actual slot token to admit and validate an
open. Only a delivered candidate may bind the core repo and publish its
`repo_id` to `AppState` in the same foreground turn. Cancelling, closing the
window or failing a replacement cannot leave an unpublished binding. Watcher
setup runs on a separate worker and checks the published repo id.
`AppState` retains `RepoSession { repo_id, query_id, generation }`.
`GraphView` reads through `CoreSession::load_graph` with a `Load` request whose
`count` is `preferences.paging.initial_count`. The session-backed graph request
always disables stash and uncommitted nodes in this wave.

Each published page retains the exact core `GraphResult` and native ref
identities. A `More` request reruns the frozen query and is delivered as a full
accumulated page; the worker compares the ordered commit IDs and parent lists
against the retained prefix. A matching page appends its new rows with the
streaming layout builder. A mismatch atomically rebuilds the retained layout,
advances the graph revision and invalidates every target captured against the
mismatched rows. Superseded or cancelled replies are discarded by job and
revision checks.

`AppState::request_more` starts one replaceable `JobSlot`; the graph view calls
it at the page boundary. `more_available`, `limit_reached` and `loading_more`
are part of the observable snapshot. The old one-shot 100k read is not a
production path.

Details and diffs use `get_change_details` / `get_change_diff` with the core
`detailsId` and `fileId` from the retained query. The panel keeps the feature
display (including signature state) but never reopens the repository.

Cancellable graph, details and diff variants receive the `JobSlot` token and
run on a job-owned read runner. Cancelling one job closes only that runner's
children; the shared runner and other jobs keep running. Graph and details
admission check that token before claiming state. Old non-cancellable
entrypoints remain for core callers.

## AppState contract

`AppState` is one entity per window. It owns the requested `PathBuf` (never
reconstructed from a display string), the application session handle, the
current `RepoSession`, selection target and epoch, graph request and revision,
the published `Arc<RepoGraph>` plus its captured `GraphResult`, pagination flags,
preferences and shared `Jobs`. Panels keep their own entity and feature-specific
state in their own module; they communicate only through `AppState`.

Read through getters. Mutate only through:

- `open_session_repo(path, repo_id, query_id, cx)` — accepted registry open:
  sets the `RepoSession`, clears the graph/selection and advances repo and graph
  revisions together.
- `open_repo(path, cx)` — fixture/path fallback only: same identity reset without
  a core repo id.
- `refresh_graph(cx)` and `refresh_now(cx)` — invalidate the snapshot and advance
  the graph revision; the previous target is retained until publication.
  `refresh_now` defers while an action or graph read owns the window.
  `graph_stale()` reports that a notice or accepted write invalidated the page;
  actions are refused until publication clears it.
- Repository-change refresh is one `AppState` policy. A `RepoChanged` notice
  carries the exact `repo_id` and monotonic watch revision; a notice for another
  binding or with a non-increasing revision is dropped before it changes state.
  The first newer notice starts a 300 ms debounce that coalesces duplicates
  into one read. A running action, a claimed graph read or `request_more`
  defers the refresh; the pending request drains exactly once when the read or
  action settles. A failed refresh keeps the visible page, sets `graph_stale()`,
  posts `Repository changed; refresh failed: <reason>` with a footer Retry, and
  keeps the loaded commit count (capped at 100000) for the retry. If metadata
  revoked the core binding, Retry revalidates the prior registry leaf and
  publishes a new binding only if the repository selection is still current.
  A repository switch cancels the debounce and every pending read.
- `begin_graph_load(graph_revision)` claims one page read for that revision and
  returns the count it must use: the retained page's loaded commit count for a
  refresh, otherwise `paging.initial_count` (also used for an empty page).
  `fail_graph_load(graph_revision,
  reason, cx)` reports a failed current read. `publish_graph` and
  `publish_session_graph` remain revision-gated. Only a live read can clear the
  stale flag, and only if no newer refresh is pending.
- `finish_action(repo_epoch, refresh_needed, cx)` is the one post-action owner:
  it releases the action flag and starts or coalesces exactly one refresh. An
  action end and a notice that arrived during the action never read twice.
- `set_graph_query(query, cx)` and `set_graph_request(GraphRequest, cx)` — replace
  the request, invalidate the snapshot and advance the graph revision.
  `GraphRequest { selection: All | Head | Branches { ref_ids, names, globs },
  options }` is the v2 request; `set_graph_query` resolves exact raw refs from
  the retained catalog. Exact selections rebind across query changes; a missing
  ref is an error, not a short-name fallback.
- `selection()` returns a `RowTarget`
  (`Commit { oid } | Stash { stash_id } | Uncommitted`);
  `select_row(graph_revision, row, cx)` and
  `select_target(graph_revision, target, cx)` resolve against the current
  snapshot and reject stale revisions or missing rows. An unchanged target does
  not notify. Only commit rows are rendered in this wave.
- `compare()`, `set_compare(from, to, cx)`, `clear_compare(cx)` — retained
  comparison targets; the endpoints must exist in the current snapshot.
- `publish_graph(graph_revision, graph, cx)` and
  `publish_session_graph(graph_revision, loaded, cx)` — gate on revision, then
  atomically publish the page, query identity, native refs and selection. Keep
  the previous target when it still exists, select the first row otherwise, and
  select nothing for an empty page. Selection epoch advances only when the
  target changes.
- `request_more(cx)` — start the replaceable page append when a session-backed
  page has more commits.
- `set_graph_display(display, cx)` and `update_preferences(patch, cx)` — display
  toggles repaint without a core read; read-affecting preference changes
  invalidate and reload the graph. Both emit `PreferencesChanged`.
- `request_action(ActionIntent, cx)` — emit the prefilled core `Action`, stamped
  row target, target description and dialog requirement. Only the actions panel
  may execute supported local writes, after its existing trust/force checks.
  A false `needs_dialog` is not consent. Read-only storage refuses it visibly.
- `open_panel(PanelKind::{Preferences, RepositorySettings, About}, cx)` — emits
  the typed open-panel request.
- `post_status(text, tone, cx)` — publish one line to the window status footer.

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
(`repo_epoch`, `graph_revision`, `RowTarget`, optional exact raw ref identity,
pointer position) and the separate `AppEvent` stream for preferences, notices
(`RepoChanged { generation }`, `PromptPending { generation }`), action requests,
panel requests, action-running changes and status changes. Row and badge
right-mouse hooks forward through `AppState` only; a badge consumes the duplicate
bubbled row event. Stale revisions and ref/commit identities that are no longer
in the snapshot are rejected. Emitting a target never changes selection and
renders no menu or action. The action engine prepares from the retained
`repo_id`/`query_id` page and the existing `action_preview_ref_id` accessor; it
does not derive raw bytes from display strings and never constructs a second
`Service`.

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
