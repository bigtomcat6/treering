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
pub mod session;
pub mod text;
pub mod view;
pub mod widgets;
