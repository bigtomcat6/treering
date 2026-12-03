//! Toolbar extension slots owned by the find toolbar.
//!
//! Later panels add one item each here instead of editing the find layout:
//!
//! - T12 adds the repository-settings (gear) entry.
//! - T14 adds the remote entry.
//! - T15 adds its own entry.
//!
//! The slot is intentionally empty in T9. No placeholder or unimplemented
//! button is rendered, and no other feature is coupled to this file yet.

use gpui::AnyElement;

/// Build the right-hand toolbar extension items. Each later task appends its
/// own element; T9 contributes none.
pub(super) fn items() -> Vec<AnyElement> {
    Vec::new()
}
