//! Shared, reusable interface widgets.
//!
//! Widgets in this module are presentation-only: they own no repository state,
//! start no core jobs and never call `run_action`. A feature owns its own state
//! and passes values and callbacks in. Stateful widgets are GPUI entities so a
//! feature can read them after an interaction; stateless widgets are builders.
//!
//! Shared keyboard conventions:
//!
//! - `Enter` activates a focused button and the default button of a modal.
//! - `Escape` cancels the active modal or closes an open select.
//! - `Tab` and `Shift-Tab` cycle focus inside a modal and wrap at the ends.
//! - A modal paints a full-window occluding backdrop, so clicks never reach
//!   the graph or panels below it, and restores the previous focus on close.

mod banner;
mod button;
mod checkbox;
mod confirm_dialog;
mod modal;
mod multi_select_list;
mod radio_group;
mod secret_input;
mod select;
mod stepper;
mod text_input;

pub use banner::{Banner, BannerTone};
pub use button::{Button, ButtonKind};
pub use checkbox::Checkbox;
pub use confirm_dialog::ConfirmDialog;
pub use modal::Modal;
pub use multi_select_list::{MultiSelectList, MultiSelectOption};
pub use radio_group::{RadioGroup, RadioOption};
pub use secret_input::SecretInput;
pub use select::{Select, SelectOption};
pub use stepper::Stepper;
pub use text_input::TextInput;
