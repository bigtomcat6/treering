//! Read-only GPUI commit browser for a real Git repository.
//!
//! The crate has a binary (`src/main.rs`) and a library so headless tests can
//! build a window from already-loaded data without a window server.
//!
//! `WindowView` owns the toolbar/sidebar/graph/detail/overlay layout. The graph
//! is an independent entity; panels are registered by one line each in
//! `mounts.rs` and communicate only through `AppState`.

pub mod app_state;
pub mod data;
pub mod graph;
pub mod jobs;
pub mod mounts;
pub mod perf_trace;
// T15's unmounted slice is compiled for debug/test builds so its integration
// target exercises the same model and read code. Production does not register
// it in `mounts.rs` until T14 installs the action-owner adapter.
#[cfg(debug_assertions)]
#[path = "features/repo_settings/mod.rs"]
pub mod repo_settings;
pub mod session;
pub mod text;
pub mod view;
pub mod widgets;

/// T16's repository view persistence model. It is not a mounted panel: the
/// graph, details and find hooks reach it only through `AppState`, which owns
/// the per-window instance and the serialized save worker.
#[path = "features/view_state/mod.rs"]
pub(crate) mod view_state;
