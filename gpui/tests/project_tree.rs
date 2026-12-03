//! Feature-owned headless harness for the project-tree sidebar.
//!
//! `mounts.rs` declares the production feature inside `Mounts::build`'s body,
//! so Rust's test collector cannot see the feature's own test module. This
//! test target includes the owned source directly and aliases the two shared
//! library modules it uses. It adds no shared library export or registration.

mod app_state {
    pub use treering::app_state::*;
}

mod data {
    pub use treering::data::*;
}

mod jobs {
    pub use treering::jobs::*;
}

mod view {
    pub use treering::view::*;
}

// The sidebar's search and alias editors reuse the shared text field. The
// production mount resolves it as `crate::widgets`; this direct-include
// harness needs the same module alias.
mod widgets {
    pub use treering::widgets::*;
}

#[path = "../src/features/project_tree/mod.rs"]
mod project_tree;
